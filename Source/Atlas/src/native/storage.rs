use super::{Result, http_agent, problem, random_token, socket_exhausted};
use super::profile::{MAX_PROFILE, Profile};
use base64::{Engine, engine::general_purpose::{STANDARD, STANDARD_NO_PAD}};
use serde_json::{Value, json};
use std::{fs, io::{ErrorKind, Write}, path::{Path, PathBuf}, time::{Duration, Instant, SystemTime, UNIX_EPOCH}};
use windows::{
    Win32::{Foundation::{HLOCAL, HWND, LocalFree}, Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    }, System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY, RegGetValueW},
    UI::Controls::Dialogs::{CommDlgExtendedError, GetOpenFileNameW, GetSaveFileNameW, OFN_FILEMUSTEXIST,
        OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW}},
    core::{PCWSTR, PWSTR, w},
};

const SUBSCRIPTION: &[u8] = b"MorphocyteOS.Subscription.1";
const MAX_SUBSCRIPTION_LINK: usize = 128 * 1024;
const DEVICE: &[u8] = b"MorphocyteOS.SubscriptionDevice.1";

pub(crate) fn load(root: &Path) -> Value {
    for name in ["native-settings.json", "settings.json", "settings.json.bak"] {
        if let Ok(raw) = fs::read_to_string(root.join(name))
            && let Ok(value) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}'))
            && value.is_object()
        {
            return value;
        }
    }
    json!({})
}

pub(crate) fn save_file(path: &Path, content: &[u8]) -> Result<()> {
    let parent = path.parent().ok_or_else(|| problem("Некорректная папка данных."))?;
    fs::create_dir_all(parent)?;
    let temporary = parent.join(format!("{}.tmp", random_token()?));
    let result = (|| -> Result<()> {
        let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&temporary)?;
        file.write_all(content)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() { let _ = fs::remove_file(temporary); }
    result
}

pub(crate) fn resolve(root: &Path, name: &str) -> PathBuf {
    root.join(name)
}

fn crypt(data: &[u8], entropy: &[u8], protect: bool) -> Result<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB { cbData: data.len().try_into()?, pbData: data.as_ptr().cast_mut() };
    let entropy = CRYPT_INTEGER_BLOB { cbData: entropy.len().try_into()?, pbData: entropy.as_ptr().cast_mut() };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        if protect {
            CryptProtectData(&input, PCWSTR::null(), Some(&entropy), None, None,
                CRYPTPROTECT_UI_FORBIDDEN, &mut output)?;
        } else {
            CryptUnprotectData(&input, None, Some(&entropy), None, None,
                CRYPTPROTECT_UI_FORBIDDEN, &mut output)?;
        }
        let response = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(output.pbData.cast())));
        Ok(response)
    }
}

pub(crate) fn protect_url(url: &str) -> Result<String> {
    if url.len() > MAX_SUBSCRIPTION_LINK { return Err(problem("Ссылка подписки превышает 128 КБ.")); }
    Ok(STANDARD.encode(crypt(url.as_bytes(), SUBSCRIPTION, true)?))
}

pub(crate) fn read_url(source: &str) -> Result<String> {
    if source.len() > MAX_SUBSCRIPTION_LINK * 2 { return Err(problem("Сохранённая ссылка недоступна.")); }
    Ok(String::from_utf8(crypt(&STANDARD.decode(source)?, SUBSCRIPTION, false)?)?)
}

fn valid_guid(value: &str) -> bool {
    value.len() == 36 && value.bytes().enumerate().all(|(index, un)| {
        if matches!(index, 8 | 13 | 18 | 23) { un == b'-' } else { un.is_ascii_hexdigit() }
    }) && value != "00000000-0000-0000-0000-000000000000"
}

fn computer_guid() -> Option<String> {
    let mut buffer = [0u16; 128];
    let mut length = (buffer.len() * 2) as u32;
    let status = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, w!("SOFTWARE\\Microsoft\\Cryptography"), w!("MachineGuid"),
        RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY, None, Some(buffer.as_mut_ptr().cast()), Some(&mut length)) };
    if status.0 != 0 { return None; }
    let value = String::from_utf16(&buffer[..buffer.iter().position(|unit| *unit == 0)?]).ok()?;
    valid_guid(&value).then_some(value)
}

fn device(root: &Path) -> Result<String> {
    let path = root.join("subscription-device-id.dat");
    let existing = match fs::read(&path) {
        Ok(data) => Some(data),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    if let Some(data) = existing {
        if data.len() > 4096 { return Err(problem("Сохранённый ID устройства повреждён.")); }
        let id = String::from_utf8(crypt(&data, DEVICE, false)?)?;
        return if valid_guid(&id) { Ok(id) } else { Err(problem("Сохранённый ID устройства повреждён.")) };
    }
    let id = match computer_guid() {
        Some(id) => id,
        None => {
            let hex = random_token()?;
            format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32])
        }
    };
    fs::create_dir_all(root)?;
    let mut file = fs::OpenOptions::new().create_new(true).write(true).open(path)?;
    file.write_all(&crypt(id.as_bytes(), DEVICE, true)?)?;
    file.sync_all()?;
    Ok(id)
}

pub(super) fn subscription_address(source: &str) -> Result<url::Url> {
    if source.len() > MAX_SUBSCRIPTION_LINK { return Err(problem("Ссылка подписки превышает 128 КБ.")); }
    let mut address = source.trim().to_owned();
    for _ in 0..8 {
        if address.get(..11).is_some_and(|prefix| prefix.eq_ignore_ascii_case("happ://add/")) {
            let payload = &address[11..];
            address = if payload.get(..8).is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
                || payload.get(..7).is_some_and(|prefix| prefix.eq_ignore_ascii_case("happ://")) {
                payload.to_owned()
            } else { super::profile::decoded_text(payload) };
        } else if let Some(decoded)=super::happ::resolve(&address)? {address=decoded;}
        else { break; }
    }
    let uri = url::Url::parse(&address).map_err(|_| problem("Некорректный адрес подписки."))?;
    if uri.scheme() == "happ" {
        return Err(problem("Для зашифрованной ссылки Happ нужна обычная HTTPS-ссылка от провайдера."));
    }
    if uri.scheme() != "https" || uri.host_str().is_none() || !uri.username().is_empty() || uri.password().is_some() {
        return Err(problem("Для подписки нужна обычная HTTPS-ссылка провайдера."));
    }
    Ok(uri)
}

pub(crate) fn download_cached(root: &Path, source: &str, previous: &Value,
    mut validate: impl FnMut(&mut Profile) -> Result<()>) -> Result<(Profile, Value)> {
    subscription_address(source)?;
    let id=device(root)?;
    let agent=http_agent(Duration::from_secs(18));
    download_with(source,previous,&mut validate,&mut |uri,origin,client,timeout| {
        let mut request=agent.get(uri.as_str()).header("User-Agent",client)
            .header("Accept","application/json, application/yaml, text/plain, */*")
            .config().http_status_as_error(false).timeout_global(Some(timeout)).build();
        if identity_allowed(uri,origin) {request=request.header("x-device-os","Windows").header("x-hwid",&id).header("x-device-model","Windows PC");}
        let response=request.call().map_err(|error| {
            if socket_exhausted(&error){return Box::new(error) as Box<dyn std::error::Error+Send+Sync>;}
            problem(match error {
                ureq::Error::Timeout(_)=>"Сервер подписки не ответил вовремя.",
                ureq::Error::HostNotFound=>"DNS не смог найти сервер подписки. Проверь адрес и DNS Windows.",
                ureq::Error::Tls(_)|ureq::Error::NativeTls(_)=>"Не удалось проверить TLS-соединение с сервером подписки. Проверь сертификат и дату Windows.",
                ureq::Error::Io(ref cause) if cause.kind()==ErrorKind::ConnectionRefused=>"Сервер подписки отклонил сетевое соединение.",
                _=>"Не удалось связаться с сервером подписки. Проверь доступность сети.",
            })
        })?;
        let (parts,mut body)=response.into_parts();
        let input=if parts.status.is_success(){body.with_config().limit(MAX_PROFILE as u64).read_to_string()
            .map_err(|error|if socket_exhausted(&error){Box::new(error) as Box<dyn std::error::Error+Send+Sync>}else{problem("Ответ подписки слишком большой или не читается.")})?}else{String::new()};
        Ok(Delivery{status:parts.status,headers:parts.headers,input})
    })
}

struct Delivery {status:ureq::http::StatusCode,headers:ureq::http::HeaderMap,input:String}
impl Delivery {
    fn status(&self)->ureq::http::StatusCode{self.status}
    fn headers(&self)->&ureq::http::HeaderMap{&self.headers}
}
fn identity_allowed(uri:&url::Url,origin:&url::Url)->bool{uri.origin()==origin.origin()}

fn download_with(source:&str,previous:&Value,validate:&mut impl FnMut(&mut Profile)->Result<()>,
    fetch:&mut impl FnMut(&url::Url,&url::Url,&str,Duration)->Result<Delivery>)->Result<(Profile,Value)> {
    let origin = subscription_address(source)?;
    let mut fallback = fragment_fallback(&origin).or_else(|| previous["ProtectedFallbackUrl"].as_str()
        .and_then(|value| read_url(value).ok()).and_then(|value| subscription_address(&value).ok()));
    let deadline = Instant::now() + Duration::from_secs(30);
    let primary_deadline=if fallback.is_some(){deadline.min(Instant::now()+Duration::from_secs(9))}else{deadline};
    let result = download_origin(&origin, &mut fallback, primary_deadline, validate, fetch);
    let (profile, mut metadata) = match result {
        Ok(result) => result,
        Err(error) if !socket_exhausted(error.as_ref()) && fallback.as_ref().is_some_and(|url| url != &origin) => {
            let target = fallback.clone().expect("fallback target");
            // Exactly one fallback operation; redirect and format retries remain bounded.
            download_origin(&target,&mut fallback,deadline,validate,fetch)
                .map_err(|backup|if socket_exhausted(backup.as_ref()){backup}else{error})?
        }
        Err(error) => return Err(error),
    };
    if metadata["ProtectedFallbackUrl"].is_null() {
        if let Some(url) = fallback { metadata["ProtectedFallbackUrl"] = json!(protect_url(url.as_str())?); }
    }
    if metadata["updateIntervalHours"].is_null() { metadata["updateIntervalHours"] = previous["updateIntervalHours"].clone(); }
    // Migration is committed only together with a successfully validated profile.
    if metadata["ProtectedUpdateUrl"].is_null() {
        if let Some(domain) = metadata["NextDomain"].as_str() {
            if let Some(next) = replace_domain(&origin, domain) { metadata["ProtectedUpdateUrl"] = json!(protect_url(next.as_str())?); }
        }
    }
    metadata.as_object_mut().expect("metadata").remove("NextDomain");
    Ok((profile, metadata))
}

fn fragment_fallback(origin: &url::Url) -> Option<url::Url> {
    let (_, query) = origin.fragment()?.split_once('?')?;
    url::form_urlencoded::parse(query.as_bytes()).find(|(key,_)| key == "fallback-url")
        .and_then(|(_,value)| subscription_address(&value).ok())
}

fn replace_domain(origin: &url::Url, domain: &str) -> Option<url::Url> {
    let domain = domain.trim();
    // A domain-only directive cannot inject credentials, a path, query or port.
    if domain.is_empty() || domain.contains(['/', ':', '@', '?', '#']) { return None; }
    let host = url::Host::parse(domain).ok()?;
    let mut next = origin.clone(); next.set_host(Some(&host.to_string())).ok()?; Some(next)
}

fn download_origin(origin: &url::Url, fallback: &mut Option<url::Url>, deadline: Instant,
    validate: &mut impl FnMut(&mut Profile) -> Result<()>,
    fetch:&mut impl FnMut(&url::Url,&url::Url,&str,Duration)->Result<Delivery>) -> Result<(Profile, Value)> {
    let allowed = |url: &url::Url| url.scheme() == "https" && url.host_str().is_some()
        && url.username().is_empty() && url.password().is_none();
    let mut uri = origin.clone();
    let clients = ["Happ/1.0 (Windows) MorphocyteOS", "v2rayN/7.0 MorphocyteOS", "clash.meta/MorphocyteOS"];
    let mut client = 0;
    let mut redirects = 0;
    // A later format retry must not hide why a successfully received profile failed.
    let mut profile_error = None;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() { return Err(profile_error.unwrap_or_else(||problem("Сервер подписки не ответил вовремя."))); }
        let response=fetch(&uri,origin,clients[client],remaining.min(Duration::from_secs(if fallback.is_some(){9}else{18})))
            .map_err(|error|if socket_exhausted(error.as_ref()){error}else{profile_error.take().unwrap_or(error)})?;
        if let Some(value) = response.headers().get("fallback-url").and_then(|v| v.to_str().ok())
            .and_then(|value| subscription_address(value).ok()) { *fallback = Some(value); }
        if response.status().is_redirection() {
            let location = response.headers().get("location").and_then(|value| value.to_str().ok())
                .ok_or_else(|| problem("Сервер вернул некорректное перенаправление."))?;
            uri = if location.get(..7).is_some_and(|prefix| prefix.eq_ignore_ascii_case("happ://")) {
                subscription_address(location)?
            } else { uri.join(location).map_err(|_| problem("Некорректное перенаправление подписки."))? };
            if !allowed(&uri) { return Err(problem("Сервер перенаправляет подписку на некорректный HTTPS-адрес.")); }
            redirects += 1;
            if redirects > 5 { return Err(problem("Сервер вернул слишком много перенаправлений.")); }
            continue;
        }
        if matches!(response.status().as_u16(), 403 | 406 | 415) && client + 1 < clients.len() {
            client += 1;
            uri = origin.clone();
            continue;
        }
        if !response.status().is_success() {
            let status=response.status().as_u16();
            return Err(profile_error.unwrap_or_else(||problem(match status {
                401|403=>format!("Провайдер отклонил доступ к подписке (HTTP {status}). Проверь ссылку и условия доступа у провайдера."),
                404|410=>format!("Ссылка подписки недоступна (HTTP {status}). Проверь её у провайдера."),
                429=>"Сервер подписки ограничил частоту запросов (HTTP 429). Повтори попытку позже.".into(),
                500..=599=>format!("Сервис подписки временно недоступен (HTTP {status}). Повтори попытку позже."),
                _=>format!("Сервер подписки вернул HTTP {status}."),
            })));
        }
        let input=response.input;
        let headers=metadata_headers(response.headers,&input);
        if let Some(value)=headers.get("fallback-url").and_then(|v|v.to_str().ok()).and_then(|value|subscription_address(value).ok()){*fallback=Some(value);}
        match parse_response(&input,headers,validate) {
            Ok(result) => return Ok(result),
            Err(error) if socket_exhausted(error.as_ref()) => return Err(error),
            Err(error) if client + 1 < clients.len() => {
                if profile_error.is_none() {profile_error=Some(error);}
                client += 1;uri = origin.clone();
            }
            Err(error) => return Err(profile_error.unwrap_or(error)),
        }
    }
}

// Keep download and replay tests on the same body + HTTP-header conversion path.
fn parse_response(input:&str,headers:ureq::http::HeaderMap,validate:&mut impl FnMut(&mut Profile)->Result<()>)->Result<(Profile,Value)> {
    let headers=metadata_headers(headers,input);
    let mut profile=Profile::parse(input)?;
    super::compat::headers(&mut profile,&headers)?;
    validate(&mut profile)?;
    Ok((profile,subscription_metadata(&headers)))
}

fn metadata_headers(mut headers: ureq::http::HeaderMap, input: &str) -> ureq::http::HeaderMap {
    for line in input.lines().map(str::trim).take_while(|line| line.is_empty() || line.starts_with('#')) {
        let Some((key,value)) = line.trim_start_matches('#').split_once(':') else { continue; };
        let key = key.trim().to_ascii_lowercase();
        if !matches!(key.as_str(),"profile-title"|"announce"|"subscription-userinfo"|"routing"|"routing-enable"|"custom-tunnel-config"|"profile-update-interval"|"support-url"|"profile-web-page-url"|"new-url"|"new-domain"|"fallback-url") || headers.contains_key(&key) { continue; }
        if let (Ok(key),Ok(value)) = (key.parse::<ureq::http::HeaderName>(),value.trim().parse::<ureq::http::HeaderValue>()) {
            headers.insert(key,value);
        }
    }
    headers
}

const MAX_HEADER_TEXT: usize = 16 * 1024;
const MAX_EXPIRY: u64 = 253_402_300_799;

fn subscription_text(text: &str, limit: usize) -> Option<String> {
    if text.len() > MAX_HEADER_TEXT { return None; }
    let text = text.trim();
    let decoded;
    let text = if text.get(..7).is_some_and(|prefix| prefix.eq_ignore_ascii_case("base64:")) {
        let encoded = text[7..].trim().replace('-', "+").replace('_', "/");
        let bytes = if encoded.ends_with('=') { STANDARD.decode(encoded) } else { STANDARD_NO_PAD.decode(encoded) };
        decoded = String::from_utf8(bytes.ok()?).ok()?;
        decoded.as_str()
    } else {
        text
    };
    let clean = text.trim().chars().filter(|ch| !ch.is_control() || *ch == '\n').take(limit).collect::<String>();
    (!clean.is_empty()).then_some(clean)
}

fn subscription_metadata(headers: &ureq::http::HeaderMap) -> Value {
    let header = |name| headers.get(name).and_then(|value| std::str::from_utf8(value.as_bytes()).ok()).unwrap_or_default();
    let checked_at = SystemTime::now().duration_since(UNIX_EPOCH).ok().and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok());
    let announcement = header("announce");
    let mut metadata = json!({
        "title": subscription_text(header("profile-title"), 256),
        "announcement": (announcement.len() <= MAX_HEADER_TEXT).then_some(announcement),
        "checkedAt": checked_at,
        "updateIntervalHours": header("profile-update-interval").parse::<u32>().ok().filter(|n| (1..=720).contains(n)),
        "supportUrl": subscription_text(header("support-url"),2048),
        "webPageUrl": subscription_text(header("profile-web-page-url"),2048),
        "ProtectedFallbackUrl": subscription_address(header("fallback-url")).ok().and_then(|url| protect_url(url.as_str()).ok()),
        "ProtectedUpdateUrl": subscription_address(header("new-url")).ok().and_then(|url| protect_url(url.as_str()).ok()),
        "NextDomain": (!header("new-domain").is_empty()).then_some(header("new-domain")),
    });
    for key in ["ProtectedFallbackUrl", "ProtectedUpdateUrl", "NextDomain"] {
        if metadata[key].is_null() { metadata.as_object_mut().expect("metadata").remove(key); }
    }
    for field in header("subscription-userinfo").split(';') {
        let Some((name, value)) = field.split_once('=') else { continue; };
        let key = name.trim().to_ascii_lowercase();
        let Ok(number) = value.trim().parse::<u64>() else { continue; };
        match key.as_str() {
            "upload" | "download" | "total" => metadata[key] = json!(number),
            "expire" if (1..=MAX_EXPIRY).contains(&number) => metadata["expires"] = json!(number),
            _ => {}
        }
    }
    metadata
}

fn format_bytes(bytes: u128) -> String {
    let mut number = bytes as f64;
    let units = ["Б", "КБ", "МБ", "ГБ", "ТБ", "ПБ", "ЭБ"];
    let mut unit = 0;
    while number >= 1024.0 && unit + 1 < units.len() {
        number /= 1024.0;
        unit += 1;
    }
    let text = format!("{number:.1}");
    format!("{} {}", text.trim_end_matches(".0").replace('.', ","), units[unit])
}

#[cfg(test)]
mod tests {
    use super::*;
    use ureq::http::{HeaderMap, HeaderValue};

    #[test]
    fn happ_add_wrappers_preserve_provider_credentials() {
        let url = "https://example.test/a%2Fb?token=a%2Bb%26c%3Dd&key=x+y";
        assert_eq!(subscription_address(url).unwrap().as_str(), url);
        assert_eq!(subscription_address(&format!("happ://add/{url}")).unwrap().as_str(), url);
        let encoded = url::form_urlencoded::byte_serialize(url.as_bytes()).collect::<String>();
        assert_eq!(subscription_address(&format!("happ://add/{encoded}")).unwrap().as_str(), url);
        assert_eq!(subscription_address(&format!("happ://add/happ://add/{url}")).unwrap().as_str(), url);
        for invalid in ["happ://crypt5/test", "happ://add/file:///local", "happ://add/https://user:pass@example.test"] {
            assert!(subscription_address(invalid).is_err());
        }
    }


    #[test]
    #[ignore]
    fn captured_http_response_roundtrips_through_saved_sources() {
        let root=PathBuf::from(std::env::var_os("ATLAS_CHECK_BACKEND").expect("isolated backend with bundled cores"));
        let cache=PathBuf::from(std::env::var_os("ATLAS_RESPONSE_CACHE").expect("protected HTTP response"));
        let response:Value=serde_json::from_slice(&crypt(&fs::read(cache).unwrap(),b"MorphocyteOS.LocalDiagnostic.1",false).unwrap()).unwrap();
        assert_eq!(response["status"],200);
        let mut headers=HeaderMap::new();
        for entry in response["headers"].as_array().unwrap() {
            let name=ureq::http::HeaderName::from_bytes(entry[0].as_str().unwrap().as_bytes()).unwrap();
            let bytes=entry[1].as_array().unwrap().iter().map(|n|n.as_u64().unwrap() as u8).collect::<Vec<_>>();
            headers.insert(name,HeaderValue::from_bytes(&bytes).unwrap());
        }
        let (profile,metadata)=parse_response(response["body"].as_str().unwrap(),headers,&mut |p|super::super::runtime::Session::validate_tunnel(&root,p)).unwrap();
        let count=profile.servers().len();let provider=profile.data["morphocyte-provider-rules"].clone();
        let profiles=root.join("Profiles");fs::create_dir_all(&profiles).unwrap();
        let initial=profiles.join("captured.yaml");save_file(&initial,serde_yaml_ng::to_string(&profile.data).unwrap().as_bytes()).unwrap();
        save_file(&root.join("native-settings.json"),&serde_json::to_vec(&json!({"ConfigPath":"Profiles/captured.yaml","NativeSubscription":{"ProtectedUrl":protect_url("https://example.test/no-network").unwrap(),"Metadata":metadata},"AutoCheckUpdates":false,"FullTunnel":false})).unwrap()).unwrap();
        let mut router=super::super::router::Router::load(root.clone(),0);
        let state=router.execute(&json!({"op":"state"})).unwrap();let first=state["sourceId"].clone();
        router.execute(&json!({"op":"rule_add","kind":"DOMAIN","value":"audit.example","route":"VPN"})).unwrap();
        router.execute(&json!({"op":"apply"})).unwrap();drop(router);
        let settings=load(&root);let saved=Profile::load(&resolve(&root,settings["ConfigPath"].as_str().unwrap())).unwrap();
        assert_eq!(saved.servers().len(),count);assert_eq!(saved.data["morphocyte-provider-rules"],provider);assert!(super::super::profile::list(&saved.data,"rules").contains(&json!("DOMAIN,audit.example,VPN")));let rules=super::super::profile::list(&saved.data,"rules");assert_eq!(rules.first(),Some(&json!("DOMAIN,audit.example,VPN")),"user rule must precede provider rules after reload");
        let mut router=super::super::router::Router::load(root.clone(),0);
        let result=router.execute(&json!({"op":"subscription_save","url":"vless://00000000-0000-4000-8000-000000000001@example.test:443#local"})).unwrap();assert_eq!(result["applied"],true);
        assert_eq!(result["state"]["sources"].as_array().unwrap().len(),2);
        router.execute(&json!({"op":"source_select","sourceId":first})).unwrap();drop(router);
        let settings=load(&root);assert_eq!(settings["NativeSourceId"],first);assert_eq!(settings["NativeSubscription"]["Metadata"],metadata);
        let restored=Profile::load(&resolve(&root,settings["ConfigPath"].as_str().unwrap())).unwrap();assert_eq!(restored.data,saved.data);
        let before=fs::read(root.join("native-settings.json")).unwrap();let mut router=super::super::router::Router::load(root.clone(),0);
        assert_eq!(router.execute(&json!({"op":"subscription_save","url":"invalid profile"})).unwrap()["applied"],false);drop(router);assert_eq!(fs::read(root.join("native-settings.json")).unwrap(),before);
        assert!(!root.join("subscription-device-id.dat").exists(),"offline response replay must not contact a provider or allocate an identity");
        println!("Full HTTP response: {count} nodes, core validation, YAML reload, rule edit/apply, source switching, restart and failed-import rollback passed.");
    }

    #[test]
    fn full_http_response_preserves_rules_dns_and_metadata_after_reload() {
        let routing=json!({"Name":"provider","ProxySites":["geosite:google"],"DirectIp":["10.0.0.0/8"],
            "RemoteDNSType":"DoH","RemoteDNSDomain":"https://dns.example/query?client=test","RemoteDNSIP":"1.1.1.1"});
        let mut headers=HeaderMap::new();
        headers.insert("routing",HeaderValue::from_str(&format!("happ://routing/onadd/{}",STANDARD.encode(routing.to_string()))).unwrap());
        headers.insert("profile-title",HeaderValue::from_static("HTTP provider"));
        headers.insert("custom-tunnel-config",HeaderValue::from_static("{\"dns\":\"system\"}"));
        let body="#profile-title: Body provider\nvless://00000000-0000-4000-8000-000000000001@example.test:443#one\nhapp://routing/off";
        let mut validated=false;
        let (profile,metadata)=parse_response(body,headers,&mut |p| {
            assert_eq!(p.data["morphocyte-provider-rules"],json!(["IP-CIDR,10.0.0.0/8,DIRECT","GEOSITE,google,VPN"]));
            assert_eq!(super::super::compat::dns(p)?["servers"][0]["type"],"local");validated=true;Ok(())
        }).unwrap();
        assert!(validated);assert_eq!(metadata["title"],"HTTP provider");
        let cached=Profile::parse(&serde_yaml_ng::to_string(&profile.data).unwrap()).unwrap();assert_eq!(cached.data,profile.data);
        assert_eq!(parse_response("invalid profile",HeaderMap::new(),&mut |_|panic!("invalid body reached validator")).err().unwrap().to_string(),Profile::parse("invalid profile").err().unwrap().to_string());
    }

    #[test]
    fn reads_encoded_provider_metadata_and_limits() {
        let mut headers = HeaderMap::new();
        let title = STANDARD.encode("🚀 Подписка");
        let announcement = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("🚀 Новость\r\nПроверь профиль");
        headers.insert("profile-title", HeaderValue::from_str(&format!("base64:{title}")).unwrap());
        headers.insert("announce", HeaderValue::from_str(&format!("BASE64:{announcement}")).unwrap());
        headers.insert("subscription-userinfo", HeaderValue::from_static("upload=512; download=512; total=4096; expire=1788307200"));
        let view = subscription_view(&subscription_metadata(&headers));
        assert_eq!(view["title"], "🚀 Подписка");
        assert_eq!(view["announcement"], "🚀 Новость\nПроверь профиль");
        assert_eq!(view["trafficLabel"], "1 КБ / 4 КБ");
        assert_eq!(view["usagePercent"], 25.);
        assert_eq!(view["expiresAt"], 1_788_307_200_000_u64);
        assert!(view["checkedAt"].as_u64().is_some());
    }

    #[test]
    fn reads_metadata_comments_and_prefers_http_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("profile-title",HeaderValue::from_static("HTTP title"));
        let metadata = subscription_metadata(&metadata_headers(headers,
            "#profile-title: Body title\n#announce: base64:VGVzdA==\n#subscription-userinfo: download=1024; total=4096\nvless://test"));
        let view = subscription_view(&metadata);
        assert_eq!(view["title"],"HTTP title");
        assert_eq!(view["announcement"],"Test");
        assert_eq!(view["usagePercent"],25.);
    }

    #[test]
    fn repairs_existing_rust_metadata_and_preserves_legacy_fields() {
        let current = subscription_view(&json!({"title":"vpnUP", "announcement":"base64:0KLQtdGB0YI="}));
        assert_eq!(current["announcement"], "Тест");
        assert!(current["checkedAt"].is_null());
        assert!(subscription_view(&json!({"announcement":"base64:?"}))["announcement"].is_null());

        let legacy = subscription_view(&json!({"Title":"Старая подписка","Announcement":"base64: как текст",
            "Download":1024,"Total":0,"CheckedAt":"2026-11-25T12:00:00Z","Expires":253_402_300_800_u64}));
        assert_eq!(legacy["announcement"], "base64: как текст");
        assert_eq!(legacy["trafficLabel"], "1 КБ / без лимита");
        assert_eq!(legacy["checkedAt"], "2026-11-25T12:00:00Z");
        assert!(legacy["expiresAt"].is_null());
    }
}

pub(crate) fn subscription_view(metadata: &Value) -> Value {
    let field = |key, legacy| metadata.get(key).or_else(|| metadata.get(legacy));
    let counter = |key, legacy| field(key, legacy).and_then(Value::as_u64);
    let title = field("title", "Title").and_then(Value::as_str);
    // Older Rust builds stored the response header as-is. The C# build stored decoded text.
    let announcement = metadata.get("announcement").and_then(Value::as_str)
        .and_then(|text| subscription_text(text, 4096))
        .or_else(|| metadata["Announcement"].as_str().map(str::to_owned));
    let total = counter("total", "Total");
    let used = match (counter("upload", "Upload"), counter("download", "Download")) {
        (None, None) => None,
        (upload, download) => Some(u128::from(upload.unwrap_or(0)) + u128::from(download.unwrap_or(0))),
    };
    let traffic = used.map(|used| {
        let limit = match total {
            Some(0) => "без лимита".to_owned(),
            Some(total) => format_bytes(total.into()),
            None => "лимит не указан".to_owned(),
        };
        format!("{} / {limit}", format_bytes(used))
    });
    let usage_percent = used.zip(total.filter(|total| *total > 0))
        .map(|(used, total)| (100.0 * used as f64 / total as f64).min(100.0));
    let expires_at = counter("expires", "Expires").filter(|expiry| (1..=MAX_EXPIRY).contains(expiry))
        .map(|expiry| expiry * 1000);
    json!({
        "title": title, "announcement": announcement, "checkedAt": field("checkedAt", "CheckedAt"),
        "trafficLabel": traffic.as_deref().or_else(|| field("trafficLabel", "TrafficLabel").and_then(Value::as_str)),
        "usagePercent": usage_percent.or_else(|| field("usagePercent", "UsagePercent").and_then(Value::as_f64)),
        "expiresAt": expires_at, "expiryLabel": field("expiryLabel", "ExpiryLabel"),
    })
}

pub(crate) fn pick_file(window: isize, title: &str, save: bool) -> Result<Option<PathBuf>> {
    let mut file = vec![0u16; 32768];
    let title = title.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    let filters = "Профили и настройки\0*.yaml;*.yml;*.json;*.txt\0Все файлы\0*.*\0\0".encode_utf16().collect::<Vec<_>>();
    let mut request = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: HWND(window as _),
        lpstrFile: PWSTR(file.as_mut_ptr()),
        nMaxFile: file.len() as u32,
        lpstrFilter: PCWSTR(filters.as_ptr()),
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_NOCHANGEDIR | OFN_PATHMUSTEXIST | if save { OFN_OVERWRITEPROMPT } else { OFN_FILEMUSTEXIST },
        ..Default::default()
    };
    let selected = if save { unsafe { GetSaveFileNameW(&mut request) } } else { unsafe { GetOpenFileNameW(&mut request) } };
    if !selected.as_bool() {
        let error = unsafe { CommDlgExtendedError() };
        return if error.0 == 0 { Ok(None) } else { Err(problem(format!("Windows не открыла выбор файла (код {}).", error.0))) };
    }
    Ok(Some(PathBuf::from(String::from_utf16(&file[..file.iter().position(|ch| *ch == 0).unwrap_or(file.len())])?)))
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    #[test]
    fn migration_headers_and_fragment_fallback_preserve_credentials_without_exposing_them() {
        let origin=subscription_address("https://old.example:8443/sub/a%2Fb?token=a%2Bb%26c#VPN?fallback-url=https%3A%2F%2Fbackup.example%2Fsub%3Fx%3Da%252Bb").unwrap();
        let fallback=fragment_fallback(&origin).unwrap();assert_eq!(fallback.as_str(),"https://backup.example/sub?x=a%2Bb");
        let next=replace_domain(&origin,"new.example").unwrap();assert_eq!(next.port(),Some(8443));assert_eq!(next.path(),origin.path());assert_eq!(next.query(),origin.query());
        for bad in ["user@evil.example","evil.example/path","https://evil.example","evil.example?token=other","evil.example:443"] {assert!(replace_domain(&origin,bad).is_none());}
        let body="#new-url: https://new.example/sub/private?token=a%2Bb\n#fallback-url: https://backup.example/sub/private\n#profile-update-interval: 2\nvless://00000000-0000-4000-8000-000000000001@example.test:443#one";
        let (_,metadata)=parse_response(body,ureq::http::HeaderMap::new(),&mut |_|Ok(())).unwrap();
        assert_eq!(metadata["updateIntervalHours"],2);
        assert_eq!(read_url(metadata["ProtectedUpdateUrl"].as_str().unwrap()).unwrap(),"https://new.example/sub/private?token=a%2Bb");
        assert!(!subscription_view(&metadata).to_string().contains("private"));assert!(!metadata.to_string().contains("new.example"));
        let mut headers=ureq::http::HeaderMap::new();headers.insert("new-url", "https://header.example/sub".parse().unwrap());
        let (_,metadata)=parse_response(body,headers,&mut |_|Ok(())).unwrap();
        assert_eq!(read_url(metadata["ProtectedUpdateUrl"].as_str().unwrap()).unwrap(),"https://header.example/sub");
    }
}

#[cfg(test)]
mod delivery_tests {
    use super::*;
    fn reply(status:u16,headers:&[(&str,&str)],input:&str)->Delivery {
        let mut map=ureq::http::HeaderMap::new();for (key,value) in headers{map.insert(ureq::http::HeaderName::from_bytes(key.as_bytes()).unwrap(),value.parse().unwrap());}
        Delivery{status:ureq::http::StatusCode::from_u16(status).unwrap(),headers:map,input:input.to_owned()}
    }
    const PROFILE:&str="vless://00000000-0000-4000-8000-000000000001@example.test:443#one";
    #[test]
    fn fallback_migration_redirects_and_format_retries_use_the_actual_download_path() {
        let mut urls=Vec::new();let mut validated=0;
        let (_,metadata)=download_with("https://primary.example/sub",&json!({"updateIntervalHours":3}),&mut |_|{validated+=1;Ok(())},&mut |uri,_,_,timeout|{
            assert!(timeout<=Duration::from_secs(18));urls.push(uri.to_string());
            Ok(if uri.host_str()==Some("primary.example"){reply(503,&[("fallback-url","https://backup.example/sub")],"")}
                else{reply(200,&[("new-domain","next.example")],PROFILE)})
        }).unwrap();
        assert_eq!(urls,vec!["https://primary.example/sub","https://backup.example/sub"]);assert_eq!(validated,1);assert_eq!(metadata["updateIntervalHours"],3);
        assert_eq!(read_url(metadata["ProtectedUpdateUrl"].as_str().unwrap()).unwrap(),"https://next.example/sub");
        let mut calls=0;let mut identities=Vec::new();
        download_with("https://primary.example/sub",&Value::Null,&mut |_|Ok(()),&mut |uri,origin,_,_|{
            calls+=1;identities.push(identity_allowed(uri,origin));Ok(if calls==1 {reply(302,&[("location","https://cdn.example/profile")],"")}else{reply(200,&[],PROFILE)})
        }).unwrap();assert_eq!(identities,vec![true,false]);
        let mut calls=0;
        assert!(download_with("https://primary.example/sub",&Value::Null,&mut |_|Ok(()),&mut |_,_,_,_|{calls+=1;Ok(reply(302,&[("location","https://primary.example/sub")],""))}).is_err());assert_eq!(calls,6);
    }
    #[test]
    fn exhaustion_and_bad_profiles_never_create_unbounded_fallback_loops() {
        let source="https://primary.example/sub#VPN?fallback-url=https%3A%2F%2Fbackup.example%2Fsub";
        let mut calls=0;
        let error=download_with(source,&Value::Null,&mut |_|Ok(()),&mut |_,_,_,_|{calls+=1;Err(std::io::Error::from_raw_os_error(10055).into())}).err().unwrap();
        assert!(socket_exhausted(error.as_ref()));assert_eq!(calls,1);
        let mut calls=0;
        let error=download_with(source,&Value::Null,&mut |_|Err(problem("bad profile")),&mut |_,_,_,_|{
            calls+=1;if calls==1{Ok(reply(200,&[],PROFILE))}else{Err(std::io::Error::from_raw_os_error(10055).into())}
        }).err().unwrap();assert!(socket_exhausted(error.as_ref()));assert_eq!(calls,2);
        let mut calls=0;
        let result=download_with(source,&Value::Null,&mut |_|Err(problem("fixture validation failure")),&mut |_,_,_,_|{calls+=1;Ok(reply(200,&[],PROFILE))});
        assert!(result.err().unwrap().to_string().contains("fixture validation failure"));assert_eq!(calls,6);
        let mut calls=0;
        download_with(source,&Value::Null,&mut |_|Ok(()),&mut |uri,_,_,timeout|{
            calls+=1;if calls==1{assert!(timeout<=Duration::from_secs(9));Err(problem("fixture timeout"))}else{assert_eq!(uri.host_str(),Some("backup.example"));Ok(reply(200,&[],PROFILE))}
        }).unwrap();assert_eq!(calls,2);
    }
}

#[cfg(test)]
mod repeated_audit_tests {
    use super::*;
    #[test]
    fn backup_socket_exhaustion_is_not_hidden_by_primary_http_failure() {
        let mut calls=0;
        let error=download_with("https://primary.example/sub#VPN?fallback-url=https%3A%2F%2Fbackup.example%2Fsub",&Value::Null,&mut |_|Ok(()),&mut |_,_,_,_| {
            calls+=1;if calls==1 {Ok(Delivery{status:ureq::http::StatusCode::SERVICE_UNAVAILABLE,headers:ureq::http::HeaderMap::new(),input:String::new()})}
            else {Err(std::io::Error::from_raw_os_error(10055).into())}
        }).err().unwrap();
        assert_eq!(calls,2);assert!(socket_exhausted(error.as_ref()),"backup error was replaced by the primary HTTP error");
    }
}
