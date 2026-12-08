use super::{Result, problem};
use super::profile::{Profile, decoded_text, decode_base64};
use serde_json::{Value, json};

pub(super) fn routing_command(input: &str) -> Result<Value> {
    let input = input.trim();
    let lower = input.to_ascii_lowercase();
    if lower == "happ://routing/off" { return Ok(json!({"enabled":false})); }
    let payload = ["happ://routing/add/", "happ://routing/onadd/"].iter()
        .find_map(|prefix| lower.starts_with(prefix).then(|| &input[prefix.len()..]))
        .ok_or_else(|| problem("Неизвестная команда маршрутизации Happ."))?;
    let payload = decoded_text(payload);
    let decoded = decode_base64(&payload).unwrap_or(payload);
    let mut value: Value = serde_json::from_str(&decoded)
        .map_err(|_| problem("Повреждён профиль маршрутизации Happ."))?;
    if !value.is_object() { return Err(problem("Некорректный профиль маршрутизации Happ.")); }
    value["enabled"] = json!(true);
    Ok(value)
}

pub(super) fn headers(profile: &mut Profile, headers: &ureq::http::HeaderMap) -> Result<()> {
    let header = |name| headers.get(name).and_then(|value| value.to_str().ok()).unwrap_or_default();
    if !header("routing").is_empty() || header("routing-enable")=="0" {
        let old=super::profile::list(&profile.data,"morphocyte-provider-rules").to_vec();
        let rules=super::profile::list(&profile.data,"rules").iter().filter(|r|!old.contains(r)).cloned().collect::<Vec<_>>();
        profile.set_rules(&rules);
        profile.data.as_object_mut().expect("profile").remove("morphocyte-provider-rules");
    }
    if !header("routing").is_empty() {
        profile.data["morphocyte-routing"] = routing_command(header("routing"))?;
    }
    if header("routing-enable") == "0" { profile.data["morphocyte-routing"] = json!({"enabled":false}); }
    // Tunnel options are separate from a provider's Xray JSON. Never inject
    // application controls into the original outbound or overwrite its DNS.
    if !header("custom-tunnel-config").is_empty() {
        let raw=header("custom-tunnel-config").trim();
        let payload=if raw.get(..7).is_some_and(|s|s.eq_ignore_ascii_case("base64:")){&raw[7..]}else{raw};
        let decoded=decode_base64(payload).unwrap_or_else(||payload.to_owned());
        let value: Value = serde_json::from_str(&decoded)
            .map_err(|_| problem("Провайдер прислал некорректный custom-tunnel-config."))?;
        if !value.is_object() { return Err(problem("Некорректные настройки туннеля от провайдера.")); }
        profile.data["morphocyte-tunnel"] = value;
    }
    materialize(profile)
}

pub(super) fn materialize(profile:&mut Profile)->Result<()> {
    if profile.data.get("morphocyte-provider-rules").is_some() {return Ok(());}
    let imported=provider_rules(profile)?;
    if !imported.is_empty() {
        let mut rules=super::profile::list(&profile.data,"rules").to_vec();
        for rule in &imported {if !rules.contains(rule) {rules.push(rule.clone());}}
        profile.set_rules(&rules);profile.data["morphocyte-provider-rules"]=json!(imported);
    }
    Ok(())
}

pub(super) fn provider_rules(profile: &Profile) -> Result<Vec<Value>> {
    let value = &profile.data["morphocyte-routing"];
    if value["enabled"] != true { return Ok(vec![]); }
    let mut result = Vec::new();
    let order = value["RouteOrder"].as_str().unwrap_or("block-direct-proxy");
    let mut targets = Vec::new();
    for key in order.split(['-', '_', ',', ' ']).chain(["block","direct","proxy"]) {
        let pair = match key.to_ascii_lowercase().as_str() {
            "block" => ("Block","REJECT"), "direct" => ("Direct","DIRECT"), "proxy" => ("Proxy","VPN"), _ => continue,
        };
        if !targets.contains(&pair) { targets.push(pair); }
    }
    for (prefix, target) in targets {
        for (suffix, ip) in [("Sites",false),("Ip",true)] {
            let field = &value[format!("{prefix}{suffix}")];
            if field.is_null() { continue; }
            let strings: Vec<&str> = match field {
                Value::Array(values) => values.iter().map(|value| value.as_str().ok_or_else(|| problem("Некорректный список правил Happ."))).collect::<Result<_>>()?,
                Value::String(value) => value.lines().flat_map(|line| line.split(',')).collect(),
                _ => return Err(problem("Некорректный список правил Happ.")),
            };
            for item in strings.into_iter().map(str::trim).filter(|item| !item.is_empty()) {
                let (kind, address) = if let Some(value) = item.strip_prefix("geosite:") { ("GEOSITE",value) }
                    else if let Some(value) = item.strip_prefix("geoip:") { ("GEOIP",value) }
                    else if ip { ("IP-CIDR",item) }
                    else if let Some(value) = item.strip_prefix("full:") { ("DOMAIN",value) }
                    else if let Some(value) = item.strip_prefix("domain:") { ("DOMAIN-SUFFIX",value) }
                    else if let Some(value) = item.strip_prefix("keyword:") { ("DOMAIN-KEYWORD",value) }
                    else if let Some(value) = item.strip_prefix("regexp:") { ("DOMAIN-REGEX",value) }
                    else { ("DOMAIN-SUFFIX",item) };
                if address.contains(',') || address.chars().any(char::is_control) { return Err(problem("Некорректное правило Happ.")); }
                result.push(json!(format!("{kind},{address},{target}")));
            }
        }
    }
    Ok(result)
}

// A resolver can be configured per profile. System mode uses Windows' resolver
// list and its existing failover policy instead of depending on a single IP.
fn dns_address(kind:&str,address:&str)->String {
    let host=if address.parse::<std::net::Ipv6Addr>().is_ok() {format!("[{address}]")} else {address.to_owned()};
    format!("{kind}://{host}")
}

pub(super) fn dns(profile: &Profile) -> Result<Value> {
    let routing=&profile.data["morphocyte-routing"];
    let tunnel=&profile.data["morphocyte-tunnel"];
    let source=tunnel["dns"].as_str().or_else(|| (profile.data["dns"]["enable"]!=false)
        .then(||profile.data["dns"]["nameserver"].as_array().and_then(|values|values.first()).and_then(Value::as_str)).flatten());
    let provider_dns=source.is_none() && routing["enabled"]==true;
    let owned;
    let source=if let Some(source)=source {Some(source)}
        else if provider_dns && routing["RemoteDNSIP"].as_str().is_some_and(|s|!s.is_empty()) {
            let ip=routing["RemoteDNSIP"].as_str().unwrap();
            let kind=routing["RemoteDNSType"].as_str().unwrap_or("udp").to_ascii_lowercase();
            let domain=routing["RemoteDNSDomain"].as_str().filter(|s|!s.is_empty()).unwrap_or(ip);
            owned=match kind.as_str() {
                "doh"|"https" if domain.starts_with("https://") =>domain.to_owned(),
                "doh"|"https"=>format!("{}/dns-query",dns_address("https",domain)),
                "dot"|"tls"=>dns_address("tls",domain),
                "dou"=>dns_address("udp",ip),"dotcp"=>dns_address("tcp",ip),other=>dns_address(other,ip),
            };
            Some(owned.as_str())
        } else {None};
    let mut server=json!({"type":"local","tag":"atlas-resolver"});
    if let Some(source)=source.filter(|s|!matches!(s.to_ascii_lowercase().as_str(),"system"|"local")) {
        let input=if source.contains("://") {source.to_owned()} else {dns_address("udp",source)};
        let url=url::Url::parse(&input).map_err(|_|problem("Некорректный DNS в профиле."))?;
        if !url.username().is_empty() || url.password().is_some() {return Err(problem("Авторизацию DNS через логин и пароль в URL использовать нельзя. Укажи HTTPS-адрес DNS с параметрами провайдера."));}
        let kind=match url.scheme() {"https"=>"https","tls"=>"tls","tcp"=>"tcp","udp"=>"udp","system"|"local"=>"local",_=>return Err(problem("Неподдерживаемый тип DNS в профиле."))};
        if kind!="local" {
            let host=url.host_str().ok_or_else(||problem("DNS в профиле не содержит адреса."))?.trim_matches(['[',']']);
            server["type"]=json!(kind);server["server"]=json!(host);
            if let Some(port)=url.port(){server["server_port"]=json!(port);}
            if kind=="https" {
                let mut path=if url.path().is_empty() || url.path()=="/" {"/dns-query".to_owned()} else {url.path().to_owned()};
                if let Some(query)=url.query() {path.push('?');path.push_str(query);}
                server["path"]=json!(path);
            }
            let pinned=provider_dns.then(||routing["RemoteDNSIP"].as_str()).flatten().filter(|s|s.parse::<std::net::IpAddr>().is_ok());
            if let Some(ip)=pinned {
                server["server"]=json!(ip);
                if matches!(kind,"https"|"tls"){server["tls"]=json!({"server_name":host});}
            } else if host.parse::<std::net::IpAddr>().is_err(){server["domain_resolver"]=json!("atlas-bootstrap");}
        }
    }
    let mut servers=vec![server];
    if servers[0].get("domain_resolver").is_some(){servers.push(json!({"type":"local","tag":"atlas-bootstrap"}));}
    Ok(json!({"servers":servers,"final":"atlas-resolver"}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine,engine::general_purpose::STANDARD};
    #[test]
    fn commands_are_not_nodes_and_do_not_change_user_tun_mode() {
        let uri = "vless://00000000-0000-4000-8000-000000000001@example.test:443#one";
        let p = Profile::parse(&format!("{uri}\nhapp://routing/off")).unwrap();
        assert_eq!(p.servers().len(),1); assert!(provider_rules(&p).unwrap().is_empty());
        let routing = json!({"Name":"provider","GlobalProxy":"true","ProxySites":["geosite:google","full:test.example"],"DirectIp":["10.0.0.0/8"]});
        let link = format!("happ://routing/onadd/{}",STANDARD.encode(routing.to_string()));
        let p = Profile::parse(&STANDARD.encode(format!("{uri}\n{link}"))).unwrap();
        assert_eq!(p.servers().len(),1);
        assert_eq!(provider_rules(&p).unwrap(), json!(["IP-CIDR,10.0.0.0/8,DIRECT","GEOSITE,google,VPN","DOMAIN,test.example,VPN"]).as_array().unwrap().clone());
        assert!(routing_command("happ://routing/unknown").is_err());
        assert_eq!(super::super::profile::list(&p.data,"rules"),super::super::profile::list(&p.data,"morphocyte-provider-rules"));
        let cached=Profile::parse(&serde_yaml_ng::to_string(&p.data).unwrap()).unwrap();assert_eq!(cached.data,p.data);
    }
    #[test]
    fn dns_preserves_query_ipv6_sni_and_system_resolver() {
        let mut p=Profile{data:json!({"dns":{"nameserver":["https://dns.example/query?token=a%2Bb%26c&client=win"]}})};
        assert_eq!(dns(&p).unwrap()["servers"][0]["path"],"/query?token=a%2Bb%26c&client=win");
        p.data["dns"]["nameserver"]=json!(["2001:4860:4860::8888"]);
        assert_eq!(dns(&p).unwrap()["servers"][0]["server"],"2001:4860:4860::8888");
        p.data["dns"]["nameserver"]=json!(["system"]);
        assert_eq!(dns(&p).unwrap()["servers"][0]["type"],"local");
        p.data["dns"]=Value::Null;
        p.data["morphocyte-routing"]=json!({"enabled":true,"RemoteDNSType":"DoT","RemoteDNSDomain":"dns.example","RemoteDNSIP":"2001:4860:4860::8888"});
        assert_eq!(dns(&p).unwrap()["servers"][0]["tls"]["server_name"],"dns.example");
        p.data["dns"]=json!({"nameserver":["https://user:pass@dns.example/query"]});assert!(dns(&p).is_err());
    }

    #[test]
    fn resolver_uses_system_or_profile_with_explicit_bootstrap() {
        let mut p = Profile {data:json!({})};
        assert_eq!(dns(&p).unwrap()["servers"][0]["type"],"local");
        p.data["dns"] = json!({"nameserver":["https://dns.example/dns-query"]});
        let value=dns(&p).unwrap(); assert_eq!(value["servers"].as_array().unwrap().len(),2);
        assert_eq!(value["servers"][0]["domain_resolver"],"atlas-bootstrap");
    }
}
