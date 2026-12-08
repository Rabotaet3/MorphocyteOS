use super::{Result, problem, http_agent};
use super::profile::{Profile};
use serde_json::{Value,json};
use std::{fs,io::{Read,Seek,SeekFrom,Cursor},net::{Ipv4Addr,Ipv6Addr},path::{Path,PathBuf},sync::Mutex,time::Duration};

static DOWNLOAD: Mutex<()> = Mutex::new(());
const MAX_ASSET: u64 = 64*1024*1024;
const MAX_ENTRY: usize = 24*1024*1024;
fn key(value: &str) -> String {
    let mut hash=0xcbf29ce484222325u64;
    for byte in value.bytes() { hash=(hash^u64::from(byte)).wrapping_mul(0x100000001b3); }
    format!("{hash:016x}")
}
fn valid_asset(path:&Path)->bool {
    fs::File::open(path).ok().is_some_and(|mut file|
        file.metadata().is_ok_and(|metadata|valid_container(&mut file,metadata.len()).is_ok()))
}
fn allowed_source(uri:&url::Url)->bool {
    uri.scheme()=="https" && uri.host_str().is_some() && uri.username().is_empty() && uri.password().is_none()
}
#[derive(Debug)]
struct DownloadError {kind:String,cause:Box<dyn std::error::Error+Send+Sync>}
impl std::fmt::Display for DownloadError {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {
        write!(f,"Не удалось загрузить {}.dat. Проверь доступ к серверу геобазы.",self.kind)
    }
}
impl std::error::Error for DownloadError {
    fn source(&self)->Option<&(dyn std::error::Error+'static)>{Some(self.cause.as_ref())}
}
fn download(mut uri:url::Url,kind:&str)->Result<Vec<u8>> {
    #[cfg(test)]
    if std::env::var_os("ATLAS_CHECK_GEO_OFFLINE").is_some(){return Err(problem("Geo download disabled by the offline test."));}
    let result=(||->Result<Vec<u8>> {
        // Asset requests never carry subscription headers or a device ID.
        let agent=http_agent(Duration::from_secs(40));
        let deadline=std::time::Instant::now()+Duration::from_secs(40);
        for _ in 0..6 {
            let remaining=deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero(){return Err(problem("Загрузка геобазы превысила 40 секунд."));}
            let response=agent.get(uri.as_str()).config().http_status_as_error(false).timeout_global(Some(remaining)).build().call()?;
            if response.status().is_redirection() {
                let location=response.headers().get("location").and_then(|v|v.to_str().ok()).filter(|s|!s.is_empty())
                    .ok_or_else(||problem("Сервер геобазы не указал адрес перенаправления."))?;
                uri=uri.join(location)?;
                if !allowed_source(&uri){return Err(problem("Небезопасное перенаправление геобазы."));}
                continue;
            }
            if !response.status().is_success(){return Err(problem(format!("Сервер геобазы вернул HTTP {}.",response.status().as_u16())));}
            let mut bytes=Vec::new();
            response.into_body().into_reader().take(MAX_ASSET+1).read_to_end(&mut bytes)?;
            return Ok(bytes);
        }
        Err(problem("Слишком много перенаправлений геобазы."))
    })();
    result.map_err(|cause|Box::new(DownloadError{kind:kind.to_owned(),cause}) as Box<dyn std::error::Error+Send+Sync>)
}
fn asset(root:&Path,profile:&Profile,kind:&str)->Result<PathBuf> {
    asset_with(root,profile,kind,download)
}
fn asset_with(root:&Path,profile:&Profile,kind:&str,fetch:impl FnOnce(url::Url,&str)->Result<Vec<u8>>)->Result<PathBuf> {
    if !matches!(kind,"geosite"|"geoip"){return Err(problem("Неизвестный вид геобазы."));}
    let field=if kind=="geosite" {"Geositeurl"}else{"Geoipurl"};
    let default=format!("https://github.com/Loyalsoldier/v2ray-rules-dat/releases/latest/download/{kind}.dat");
    let source=profile.data["morphocyte-routing"][field].as_str().filter(|s|!s.is_empty()).unwrap_or(&default);
    let uri=url::Url::parse(source).map_err(|_|problem("Некорректный адрес геобазы."))?;
    if !allowed_source(&uri){return Err(problem("Для геобазы нужен HTTPS-адрес без логина и пароля."));}
    let path=root.join("Geo").join(format!("{}-{kind}.dat",key(source)));
    if valid_asset(&path){return Ok(path);}
    // The standard snapshot ships beside the cores. Custom provider sources
    // must keep their own data and must never silently use this default.
    if source==default {
        let bundled=root.join("ThirdPartySource/Geo").join(format!("{kind}.dat"));
        if valid_asset(&bundled){return Ok(bundled);}
    }
    let _guard=DOWNLOAD.lock().map_err(|_|problem("Загрузка геобазы прервана."))?;
    if valid_asset(&path){return Ok(path);}
    let bytes=fetch(uri,kind)?;
    valid_container(&mut Cursor::new(&bytes),bytes.len() as u64)?;
    super::storage::save_file(&path,&bytes)?;
    Ok(path)
}
fn varint(bytes:&[u8], at:&mut usize) -> Result<u64> {
    let mut value=0u64;
    for shift in (0..70).step_by(7) {
        let byte=*bytes.get(*at).ok_or_else(||problem("Повреждённая геобаза."))?; *at+=1;
        if shift==63 && byte>1 { break; }
        value|=u64::from(byte&127)<<shift;
        if byte<128 { return Ok(value); }
    }
    Err(problem("Некорректное число в геобазе."))
}
struct Field<'a>{number:u64,bytes:&'a [u8],integer:u64}
fn next_field<'a>(bytes:&'a [u8],at:&mut usize)->Result<Option<Field<'a>>> {
    if *at==bytes.len() {return Ok(None);}
    let tag=varint(bytes,at)?;
    if tag>>3==0 {return Err(problem("Некорректный номер поля в геобазе."));}
    let mut value=Field{number:tag>>3,bytes:&[],integer:0};
    match tag&7 {
        0=>value.integer=varint(bytes,at)?,
        1|5=> {let size=if tag&7==1 {8} else {4};*at=at.checked_add(size).filter(|n|*n<=bytes.len()).ok_or_else(||problem("Повреждённая геобаза."))?;},
        2=> {let size=usize::try_from(varint(bytes,at)?)?;let end=at.checked_add(size).filter(|n|*n<=bytes.len()).ok_or_else(||problem("Повреждённая геобаза."))?;value.bytes=&bytes[*at..end];*at=end;},
        _=>return Err(problem("Неизвестный формат геобазы.")),
    }
    Ok(Some(value))
}
fn fields(bytes:&[u8]) -> Result<Vec<Field<'_>>> {
    let mut at=0;let mut result=Vec::new();
    while let Some(value)=next_field(bytes,&mut at)? {
        if result.len()>150_000 {return Err(problem("В записи геобазы слишком много полей."));}
        result.push(value);
    }
    Ok(result)
}
fn country_matches(bytes:&[u8],country:&str)->Result<bool> {
    let mut at=0;
    while let Some(field)=next_field(bytes,&mut at)? {
        if field.number==1 {return Ok(std::str::from_utf8(field.bytes).is_ok_and(|s|s.eq_ignore_ascii_case(country)));}
    }
    Ok(false)
}
fn read_varint(file:&mut impl Read)->Result<Option<u64>> {
    let mut bytes=Vec::with_capacity(10);
    for _ in 0..10 { let mut byte=[0];if file.read(&mut byte)?==0 { return if bytes.is_empty(){Ok(None)}else{Err(problem("Обрезанная геобаза."))}; }bytes.push(byte[0]);if byte[0]<128 {return varint(&bytes,&mut 0).map(Some);} }
    Err(problem("Некорректная геобаза."))
}
fn valid_container(reader:&mut (impl Read+Seek),length:u64)->Result<()> {
    if length==0 || length>MAX_ASSET {return Err(problem("Геобаза пуста или превышает 64 МБ."));}
    let mut count=0;
    while let Some(header)=read_varint(reader)? {
        if header!=10 {return Err(problem("Некорректная структура геобазы."));}
        let size=read_varint(reader)?.ok_or_else(||problem("Обрезанная геобаза."))?;
        let end=reader.stream_position()?.checked_add(size).filter(|n|*n<=length)
            .ok_or_else(||problem("Обрезанная геобаза."))?;
        if size==0 || size>MAX_ENTRY as u64 {return Err(problem("Некорректный размер раздела геобазы."));}
        reader.seek(SeekFrom::Start(end))?;count+=1;
    }
    if count==0 {return Err(problem("Геобаза не содержит разделов."));}Ok(())
}
fn extract(path:&Path,kind:&str,tag:&str)->Result<Vec<Value>> {
    let (country,attribute)=tag.split_once('@').map_or((tag,None),|(a,b)|(a,Some(b)));
    if country.is_empty() || tag.len()>160 {return Err(problem("Пустая или слишком длинная категория геобазы."));}
    let mut file=fs::File::open(path)?;let mut found=false;let mut rules=Vec::new();
    while let Some(header)=read_varint(&mut file)? {
        if header!=10 {return Err(problem("Неизвестная структура геобазы."));}
        let size=read_varint(&mut file)?.ok_or_else(||problem("Обрезанная геобаза."))? as usize;
        if size>MAX_ENTRY {return Err(problem("Раздел геобазы превышает допустимый размер."));}
        let mut entry=vec![0;size];file.read_exact(&mut entry)?;
        // Categories may contain hundreds of thousands of records. Inspect the
        // name first, then stream only the requested category without a field index.
        if !country_matches(&entry,country)? {continue;}
        found=true;
        if kind=="geoip" && attribute.is_some() {return Err(problem("Атрибуты поддерживаются только для GEOSITE."));}
        let mut grouped:std::collections::BTreeMap<&str,Vec<Value>>=Default::default();
        let mut at=0;let mut inverse=false;
        while let Some(field)=next_field(&entry,&mut at)? {
            if field.number==3 && field.integer==1 {inverse=true;}
            if field.number!=2 {continue;}
            let item=fields(field.bytes)?;
            if kind=="geoip" {
                let bytes=item.iter().find(|f|f.number==1).map_or(&[][..],|f|f.bytes);
                let prefix=item.iter().find(|f|f.number==2).map_or(0,|f|f.integer);
                let ip=match bytes.len() {4 if prefix<=32 => Ipv4Addr::from(<[u8;4]>::try_from(bytes)?).to_string(),16 if prefix<=128=>Ipv6Addr::from(<[u8;16]>::try_from(bytes)?).to_string(),_=>return Err(problem("Некорректная подсеть в геобазе."))};
                grouped.entry("ip_cidr").or_default().push(json!(format!("{ip}/{prefix}")));
            } else {
                if let Some(attribute)=attribute {
                    let wanted=attribute.trim_start_matches('!');
                    let present=item.iter().filter(|f|f.number==3).any(|f| fields(f.bytes).is_ok_and(|v|v.iter().any(|f|f.number==1 && f.bytes==wanted.as_bytes())));
                    if present==attribute.starts_with('!') {continue;}
                }
                let category=item.iter().find(|f|f.number==1).map_or(0,|f|f.integer);
                let domain=item.iter().find(|f|f.number==2).and_then(|f|std::str::from_utf8(f.bytes).ok()).ok_or_else(||problem("Повреждённый домен в геобазе."))?;
                if domain.len()>4096 {return Err(problem("Слишком длинное правило в геобазе."));}
                let field=match category {0=>"domain_keyword",1=>"domain_regex",2=>"domain_suffix",3=>"domain",_=>return Err(problem("Неизвестный тип домена в геобазе."))};
                grouped.entry(field).or_default().push(json!(domain));
            }
        }
        for (field,values) in grouped {let mut rule=json!({});rule[field]=json!(values);rules.push(rule);}
        if kind=="geoip" && inverse { rules=vec![json!({"type":"logical","mode":"or","rules":rules,"invert":true})]; }
        break;
    }
    if !found || rules.is_empty() {return Err(problem(format!("В {kind}.dat отсутствует категория {tag}.")));}
    Ok(rules)
}
pub(super) fn configure(root:&Path,profile:&Profile,config:&mut Value)->Result<()> {
    let Some(rules)=config["route"]["rules"].as_array_mut() else {return Ok(());};
    let mut sets=std::collections::BTreeMap::new();
    for rule in rules {
        let Some(value)=rule.as_object_mut().and_then(|o|o.remove("morphocyte-geo")) else {continue;};
        let category=value.as_str().ok_or_else(||problem("Некорректное геоправило."))?;
        let (kind,tag)=category.split_once(':').ok_or_else(||problem("Некорректное геоправило."))?;
        let id=format!("atlas-geo-{}",key(category));
        if !sets.contains_key(&id) {let path=asset(root,profile,kind)?;sets.insert(id.clone(),json!({"type":"inline","tag":id,"rules":extract(&path,kind,tag)?}));}
        rule["rule_set"]=json!([id]);
    }
    if !sets.is_empty() {let mut existing=super::profile::list(&config["route"],"rule_set").to_vec();existing.extend(sets.into_values());config["route"]["rule_set"]=json!(existing);}
    Ok(())
}
pub(super) fn xray(root:&Path,directory:&Path,profile:&Profile,config:&Value)->Result<()> {
    fn contains(value:&Value,prefix:&str)->bool {match value {Value::String(s)=>s.starts_with(prefix),Value::Array(a)=>a.iter().any(|v|contains(v,prefix)),Value::Object(o)=>o.values().any(|v|contains(v,prefix)),_=>false}}
    for kind in ["geoip","geosite"] {
        if !contains(config,&format!("{kind}:")) {continue;}
        let destination=directory.join(format!("{kind}.dat"));
        if destination.exists() {continue;}
        let path=asset(root,profile,kind)?;
        if fs::hard_link(&path,&destination).is_err() {fs::copy(path,destination)?;}
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn protobuf_rejects_truncation_and_oversized_varints() {
        assert!(fields(&[10,5,1]).is_err());assert!(varint(&[255;12],&mut 0).is_err());
        assert_eq!(fields(&[8,3,18,1,b'a']).unwrap().len(),2);
    }
    #[test]
    fn large_categories_are_streamed_without_blocking_other_categories() {
        fn encoded(mut n:usize)->Vec<u8> {let mut out=Vec::new();loop {let byte=(n&127) as u8;n>>=7;out.push(if n==0 {byte}else{byte|128});if n==0 {return out;}}}
        fn entry(out:&mut Vec<u8>,name:&str,count:usize) {
            let mut section=vec![10,name.len() as u8];section.extend(name.as_bytes());
            // RootDomain a.test, encoded as a repeated protobuf Domain message.
            for _ in 0..count {section.extend([18,10,8,2,18,6,b'a',b'.',b't',b'e',b's',b't']);}
            out.push(10);out.extend(encoded(section.len()));out.extend(section);
        }
        let root=std::env::temp_dir().join(format!("atlas-large-geo-{}",super::super::random_token().unwrap()));fs::create_dir_all(&root).unwrap();
        let path=root.join("geosite.dat");let mut bytes=Vec::new();entry(&mut bytes,"LARGE",150_010);entry(&mut bytes,"SMALL",1);fs::write(&path,bytes).unwrap();
        assert_eq!(extract(&path,"geosite","small").unwrap(),vec![json!({"domain_suffix":["a.test"]})]);
        let rules=extract(&path,"geosite","large").unwrap();assert_eq!(rules[0]["domain_suffix"].as_array().unwrap().len(),150_010);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn corrupt_cache_is_not_accepted_as_a_geo_database() {
        for bytes in [&[][..],&[10][..],&[10,9,1][..],&[10,0][..],&[8,1][..]] {
            assert!(valid_container(&mut Cursor::new(bytes),bytes.len() as u64).is_err());
        }
        let bytes=[10,2,8,1,10,2,8,2];assert!(valid_container(&mut Cursor::new(bytes),bytes.len() as u64).is_ok());
    }
    #[test]
    fn extract_domain_types_attributes_and_cidr() {
        let root=std::env::temp_dir().join(format!("atlas-geo-{}",super::super::random_token().unwrap()));fs::create_dir_all(&root).unwrap();
        // google: RootDomain example.test and Full exact.test with @cn.
        let domain=[8,2,18,12,b'e',b'x',b'a',b'm',b'p',b'l',b'e',b'.',b't',b'e',b's',b't'];
        let mut entry=vec![10,6];entry.extend(b"GOOGLE");entry.extend([18,domain.len() as u8]);entry.extend(domain);
        let mut data=vec![10,entry.len() as u8];data.extend(entry);let path=root.join("geosite.dat");fs::write(&path,data).unwrap();
        assert_eq!(extract(&path,"geosite","google").unwrap(),vec![json!({"domain_suffix":["example.test"]})]);
        assert!(extract(&path,"geosite","missing").is_err());assert!(extract(&path,"geosite","google@cn").is_err());
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod bundled_tests {
    use super::*;
    fn root()->PathBuf {
        let path=std::env::temp_dir().join(format!("atlas-bundled-geo-{}",super::super::random_token().unwrap()));
        fs::create_dir_all(&path).unwrap();path
    }
    fn dataset()->Vec<u8> {
        let domain=[8,2,18,6,b'a',b'.',b't',b'e',b's',b't'];
        let mut section=vec![10,6];section.extend(b"GOOGLE");section.extend([18,domain.len() as u8]);section.extend(domain);
        let mut bytes=vec![10,section.len() as u8];bytes.extend(section);bytes
    }
    fn put_bundle(root:&Path,bytes:&[u8])->PathBuf {
        let folder=root.join("ThirdPartySource/Geo");fs::create_dir_all(&folder).unwrap();
        let path=folder.join("geosite.dat");fs::write(&path,bytes).unwrap();path
    }
    #[test]
    fn fresh_install_can_resolve_standard_geosite_with_the_network_offline() {
        let root=root();let bundled=put_bundle(&root,&dataset());let profile=Profile{data:json!({})};
        let resolved=asset_with(&root,&profile,"geosite",|_,_|Err(problem("network is offline"))).unwrap();
        assert_eq!(resolved,bundled);assert!(!root.join("Geo").exists());
        assert_eq!(extract(&resolved,"geosite","google").unwrap(),vec![json!({"domain_suffix":["a.test"]})]);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn valid_local_cache_avoids_network_and_missing_bundle() {
        let root=root();let profile=Profile{data:json!({})};let expected=root.join("Geo/0cb8103491e099db-geosite.dat");fs::create_dir_all(expected.parent().unwrap()).unwrap();fs::write(&expected,dataset()).unwrap();
        assert_eq!(asset_with(&root,&profile,"geosite",|_,_|panic!("cached data must not be downloaded")).unwrap(),expected);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn custom_provider_database_is_not_replaced_by_the_standard_bundle() {
        let root=root();put_bundle(&root,&dataset());let profile=Profile{data:json!({"morphocyte-routing":{"Geositeurl":"https://geo.example.test/custom.dat"}})};
        let result=asset_with(&root,&profile,"geosite",|uri,_|{assert_eq!(uri.host_str(),Some("geo.example.test"));Err(problem("offline custom source"))});
        assert!(result.is_err());assert!(!root.join("Geo").exists());fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn corrupt_bundle_uses_a_validated_download_and_does_not_cache_html() {
        let root=root();put_bundle(&root,b"<html>bad proxy response</html>");let profile=Profile{data:json!({})};
        assert!(asset_with(&root,&profile,"geosite",|_,_|Ok(b"<html>not a database</html>".to_vec())).is_err());
        assert!(!root.join("Geo").exists());
        let path=asset_with(&root,&profile,"geosite",|_,_|Ok(dataset())).unwrap();assert_eq!(path,root.join("Geo/0cb8103491e099db-geosite.dat"));
        assert!(valid_asset(&path));fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn corrupt_cache_can_use_the_standard_bundle_without_network() {
        let root=root();let bundled=put_bundle(&root,&dataset());let cache=root.join("Geo/0cb8103491e099db-geosite.dat");
        fs::create_dir_all(cache.parent().unwrap()).unwrap();fs::write(&cache,b"<html>not a database</html>").unwrap();
        let profile=Profile{data:json!({})};assert_eq!(asset_with(&root,&profile,"geosite",|_,_|panic!("standard bundle must be enough")).unwrap(),bundled);
        assert_eq!(fs::read(&cache).unwrap(),b"<html>not a database</html>");fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn standard_geoip_bundle_is_also_usable_offline() {
        let root=root();let folder=root.join("ThirdPartySource/Geo");fs::create_dir_all(&folder).unwrap();
        let cidr=[10,4,10,0,0,0,16,8];let mut entry=vec![10,7];entry.extend(b"PRIVATE");entry.extend([18,cidr.len() as u8]);entry.extend(cidr);
        let mut data=vec![10,entry.len() as u8];data.extend(entry);let bundled=folder.join("geoip.dat");fs::write(&bundled,data).unwrap();
        let profile=Profile{data:json!({})};let path=asset_with(&root,&profile,"geoip",|_,_|Err(problem("offline"))).unwrap();
        assert_eq!(path,bundled);assert_eq!(extract(&path,"geoip","private").unwrap(),vec![json!({"ip_cidr":["10.0.0.0/8"]})]);fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn unsafe_source_is_rejected_before_a_bundle_or_download_is_used() {
        let root=root();put_bundle(&root,&dataset());let profile=Profile{data:json!({"morphocyte-routing":{"Geositeurl":"http://example.test/geosite.dat"}})};
        assert!(asset_with(&root,&profile,"geosite",|_,_|panic!("unsafe source must not be fetched")).is_err());
        assert!(asset_with(&root,&profile,"../geosite",|_,_|panic!("unknown kind must not be fetched")).is_err());fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn socket_exhaustion_remains_typed_and_diagnostics_do_not_reveal_urls() {
        let error=DownloadError{kind:"geosite".into(),cause:std::io::Error::from_raw_os_error(10055).into()};
        assert!(super::super::socket_exhausted(&error));assert!(super::super::error_message(&error).contains("10055"));
        let error=DownloadError{kind:"geosite".into(),cause:problem("https://example.test/secret?token=private")};
        assert!(!error.to_string().contains("secret"));assert!(!error.to_string().contains("private"));
    }
}
