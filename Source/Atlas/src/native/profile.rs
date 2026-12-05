use super::{Result, problem};
use base64::{Engine, engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD}};
use serde_json::{Value, json};
use std::{collections::HashSet, path::Path};
use url::Url;

pub(crate) const MAX_PROFILE: usize = 8 * 1024 * 1024;

#[derive(Clone)]
pub(crate) struct Profile {
    pub(crate) data: Value,
}

pub(crate) fn text<'a>(node: &'a Value, field: &str) -> &'a str {
    node[field].as_str().unwrap_or_default()
}

pub(crate) fn list<'a>(node: &'a Value, field: &str) -> &'a [Value] {
    node[field].as_array().map_or(&[], Vec::as_slice)
}

pub(crate) fn is_section(node: &Value) -> bool {
    let name = text(node, "name");
    if !name.contains(['⬇', '↓']) { return false; }
    let host = &node["server"];
    if let Some(address) = host.as_u64() { return address <= 255; }
    host.as_str().is_some_and(|value| {
        value.parse::<u8>().is_ok() || value.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| ip.octets()[..3] == [0, 0, 0])
    })
}

impl Profile {
    pub(crate) fn load(path: &Path) -> Result<Self> {
        if path.metadata()?.len() > MAX_PROFILE as u64 { return Err(problem("Профиль слишком большой.")); }
        Self::parse(&std::fs::read_to_string(path)?)
    }

    pub(crate) fn parse(input: &str) -> Result<Self> {
        Self::parse_nested(input, 0)
    }

    fn parse_nested(input: &str, depth: usize) -> Result<Self> {
        let input = input.trim_start_matches('\u{feff}').trim();
        if input.is_empty() || input.len() > MAX_PROFILE || depth > 3 {
            return Err(problem("Профиль пустой или превышает допустимый размер."));
        }
        let body = input.starts_with('#').then(|| input.lines().filter(|line| !line.trim_start().starts_with('#')).collect::<Vec<_>>().join("\n"));
        let packed = body.as_deref().unwrap_or(input);
        let packed = if packed.get(..7).is_some_and(|prefix| prefix.eq_ignore_ascii_case("base64:")) { &packed[7..] } else { packed };
        if let Some(decoded) = decode_base64(packed) {
            return Self::parse_nested(&decoded, depth + 1);
        }
        let mut sing_sources = Vec::new();
        let mut data = if let Ok(value) = serde_json::from_str::<Value>(input) {
            if let Some(inner) = value.as_str() { return Self::parse_nested(inner, depth + 1); }
            if value.get("proxies").is_some() {
                value
            } else {
                let entries = value.as_array().map_or(std::slice::from_ref(&value), Vec::as_slice);
                let mut nodes = Vec::new();
                for (index, entry) in entries.iter().enumerate() {
                    if !entry.is_object() || list(entry, "outbounds").is_empty() {
                        return Err(problem("JSON не содержит профиля Xray."));
                    }
                    if list(entry, "outbounds").iter().all(|node| node.get("type").is_some()) {
                        let source = sing_sources.len();
                        sing_sources.push(entry["outbounds"].clone());
                        for outbound in list(entry,"outbounds").iter().filter(|node| !matches!(text(node,"type"),
                            "direct" | "block" | "dns" | "selector" | "urltest")) {
                            nodes.push(json!({"name":outbound["tag"],"type":"sing-box",
                                "sing-box-tag":outbound["tag"],"sing-box-source":source,
                                "server":outbound["server"],"port":outbound["server_port"],
                                "sing-box-type":outbound["type"],"sing-box-detour":outbound["detour"]}));
                        }
                        continue;
                    }
                    let name = entry["remarks"].as_str().filter(|name| !name.trim().is_empty())
                        .map(str::to_owned).unwrap_or_else(|| format!("Xray {}", index + 1));
                    nodes.push(json!({"name": name, "type": "xray-profile", "xray-json": entry.to_string()}));
                }
                Self::from_nodes(nodes)?
            }
        } else if let Ok(value) = serde_yaml_ng::from_str::<Value>(input)
            && value.is_object() && (value.get("proxies").is_some() || value.get("proxy-groups").is_some())
        {
            value
        } else {
            let nodes = input.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#'))
                .map(parse_link).collect::<Result<Vec<_>>>()?;
            Self::from_nodes(nodes)?
        };
        if !sing_sources.is_empty() { data["morphocyte-sing-box"] = json!(sing_sources); }
        let mut names = HashSet::new();
        for entry in list(&data, "proxies").iter().chain(list(&data, "proxy-groups")) {
            let name = text(entry, "name");
            if name.is_empty() || name.len() > 256 || name.chars().any(char::is_control)
                || matches!(name, "DIRECT" | "REJECT" | "REJECT-DROP" | "atlas-vpn") || !names.insert(name)
            {
                return Err(problem("Профиль содержит пустое, повторяющееся или зарезервированное имя сервера."));
            }
        }
        Ok(Self { data })
    }

    fn from_nodes(mut nodes: Vec<Value>) -> Result<Value> {
        if nodes.is_empty() { return Err(problem("В профиле не найдено серверов.")); }
        let mut names = HashSet::new();
        for node in &mut nodes {
            let mut base = String::new();
            for ch in text(node,"name").trim().chars().filter(|ch| !ch.is_control()) {
                if base.len() + ch.len_utf8() > 220 { break; }
                base.push(ch);
            }
            let base = if base.is_empty() || matches!(base.as_str(), "DIRECT" | "REJECT" | "REJECT-DROP" | "VPN" | "atlas-vpn") {
                "Сервер".to_owned()
            } else { base };
            let mut name = base.clone();
            for suffix in 2.. {
                if names.insert(name.clone()) { break; }
                name = format!("{base} ({suffix})");
            }
            node["name"] = json!(name);
        }
        let members = nodes.iter().map(|node| node["name"].clone()).collect::<Vec<_>>();
        Ok(json!({"proxies": nodes, "proxy-groups": [{"name": "VPN", "type": "select", "proxies": members}],
            "rules": []}))
    }

    pub(crate) fn servers(&self) -> Vec<&Value> {
        list(&self.data, "proxies").iter().filter(|node| !is_section(node) && !matches!(text(node, "type"), "direct" | "reject")
            && node.get("morphocyte-section").is_none()).collect()
    }

    pub(crate) fn set_rules(&mut self, rules: &[Value]) {
        self.data["rules"] = json!(rules);
    }
}

fn decode_base64(input: &str) -> Option<String> {
    let packed = input.split_whitespace().collect::<String>();
    [STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD].into_iter()
        .find_map(|codec| codec.decode(&packed).ok().and_then(|bytes| String::from_utf8(bytes).ok()))
}

pub(crate) fn decoded_text(value: &str) -> String {
    let encoded = format!("value={}",value.replace('+',"%2B").replace('&',"%26"));
    url::form_urlencoded::parse(encoded.as_bytes()).next().map(|(_,value)| value.into_owned()).unwrap_or_default()
}

fn parse_link(line: &str) -> Result<Value> {
    let (scheme, content) = line.split_once("://").ok_or_else(|| problem("Не удалось разобрать ссылку сервера."))?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme == "vmess" { return parse_vmess(content); }
    if matches!(scheme.as_str(), "ss" | "socks" | "socks5") {
        return parse_encoded_proxy(&scheme, content);
    }
    let link = Url::parse(line).map_err(|_| problem("Не удалось разобрать ссылку сервера."))?;
    let kind = match link.scheme() {
        "vless" => "vless", "trojan" => "trojan", "hysteria2" | "hy2" => "hysteria2",
        _ => return Err(problem(format!("Не поддерживается схема ссылки {scheme}. Используй Xray JSON или Clash YAML для этого протокола."))),
    };
    let name = link.fragment().map(decoded_text).unwrap_or_else(|| link.host_str().unwrap_or_default().to_owned());
    let query: std::collections::HashMap<_, _> = link.query_pairs().map(|(key, value)| (key.to_ascii_lowercase(), value)).collect();
    let opt = |key: &str| query.get(key).map(AsRef::as_ref).unwrap_or_default();
    let mut node = json!({"type":kind, "name": name, "server": link.host_str(), "port": link.port().unwrap_or(443)});
    if matches!(kind, "hysteria2" | "vless" | "trojan")
        && (["fm","pcs","extra"].iter().any(|key| query.contains_key(*key)) ||
            matches!(opt("type"),"xhttp"|"splithttp") || query.contains_key("fragment") || query.contains_key("noises")) {
        node["type"] = json!("xray");
        node["xray-link"] = json!(line);
        return Ok(node);
    }
    if kind == "vless" {
        node["uuid"] = json!(link.username());
        if !opt("flow").is_empty() { node["flow"] = json!(opt("flow")); }
    } else {
        node["password"] = json!(decoded_text(link.username()) + &link.password().map(|pass| format!(":{}", decoded_text(pass))).unwrap_or_default());
    }
    let security = opt("security");
    if matches!(security, "tls" | "reality") || matches!(kind, "trojan" | "hysteria2") {
        node["tls"] = json!(true);
        if !opt("sni").is_empty() { node["servername"] = json!(opt("sni")); }
        if !opt("fp").is_empty() { node["client-fingerprint"] = json!(opt("fp")); }
        if !opt("alpn").is_empty() { node["alpn"] = json!(opt("alpn").split(',').collect::<Vec<_>>()); }
        node["skip-cert-verify"] = json!(["insecure", "allowinsecure"].iter().any(|key| matches!(opt(key), "1" | "true")));
        if security == "reality" {
            node["reality-opts"] = json!({"public-key": opt("pbk"), "short-id": opt("sid")});
        }
    } else if !matches!(security, "" | "none") {
        return Err(problem("Неподдерживаемый режим TLS в ссылке."));
    }
    match opt("type") {
        "" | "tcp" | "raw" => {}
        "ws" => {
            node["network"] = json!("ws");
            node["ws-opts"] = json!({"path": opt("path")});
            if !opt("host").is_empty() { node["ws-opts"]["headers"] = json!({"Host":opt("host")}); }
        }
        "grpc" => {
            node["network"] = json!("grpc");
            node["grpc-opts"] = json!({"grpc-service-name": opt("servicename")});
        }
        "httpupgrade" => {
            node["network"] = json!("httpupgrade");
            node["httpupgrade-opts"] = json!({"path":opt("path"),"host":opt("host")});
        }
        _ => return Err(problem("Транспорт этой ссылки пока требуется импортировать как JSON Xray.")),
    }
    if !opt("obfs").is_empty() {
        node["obfs"] = json!(opt("obfs"));
        node["obfs-password"] = json!(opt("obfs-password"));
    }
    if kind == "hysteria2" {
        if !opt("auth").is_empty() { node["password"] = json!(opt("auth")); }
        let ports = if !opt("mport").is_empty() { opt("mport") } else { opt("port") };
        if !ports.is_empty() { node["ports"] = json!(ports); }
        if !opt("mporthopint").is_empty() { node["hop-interval"] = json!(opt("mporthopint")); }
    }
    Ok(node)
}

fn parse_encoded_proxy(scheme: &str, content: &str) -> Result<Value> {
    let invalid = || problem("Некорректная ссылка Shadowsocks или SOCKS.");
    let (address, title) = content.split_once('#').unwrap_or((content, ""));
    let unpacked = if address.contains('@') { address.to_owned() }
        else { decode_base64(address).ok_or_else(invalid)? };
    let (authority, query) = unpacked.split_once('?').unwrap_or((&unpacked, ""));
    let (credentials, endpoint) = authority.rsplit_once('@').unwrap_or(("", authority));
    let credentials = decode_base64(credentials).unwrap_or_else(|| decoded_text(credentials));
    let endpoint = Url::parse(&format!("socks5://{}", endpoint.trim_end_matches('/'))).map_err(|_| invalid())?;
    let host = endpoint.host_str().ok_or_else(invalid)?;
    let port = endpoint.port().ok_or_else(invalid)?;
    let mut node = json!({"type":if scheme == "ss" { "ss" } else { "socks5" },
        "name":if title.is_empty() { host.to_owned() } else { decoded_text(title) },"server":host,"port":port});
    if scheme == "ss" {
        let (cipher, password) = credentials.split_once(':').ok_or_else(invalid)?;
        node["cipher"] = json!(cipher);
        node["password"] = json!(password);
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            if key == "plugin" && !value.is_empty() {
                let (plugin, options) = value.split_once(';').unwrap_or((&value, ""));
                node["plugin"] = json!(plugin);
                node["plugin-opts"] = json!(options);
            }
        }
    } else if !credentials.is_empty() {
        let (user, pass) = credentials.split_once(':').ok_or_else(invalid)?;
        node["username"] = json!(user);
        node["password"] = json!(pass);
    }
    Ok(node)
}

fn parse_vmess(content: &str) -> Result<Value> {
    let invalid = || problem("Некорректная ссылка VMess.");
    let raw = decode_base64(content.split('#').next().unwrap_or(content)).ok_or_else(invalid)?;
    let source: Value = serde_json::from_str(&raw).map_err(|_| invalid())?;
    let number = |key| source[key].as_u64().or_else(|| source[key].as_str()?.parse().ok());
    let mut node = json!({"type":"vmess","name":source["ps"].as_str().unwrap_or("VMess"),
        "server":source["add"],"port":number("port").ok_or_else(invalid)?,"uuid":source["id"],
        "alterId":number("aid").unwrap_or(0),"cipher":source["scy"].as_str().unwrap_or("auto"),
        "tls":text(&source,"tls") == "tls"});
    for (from, to) in [("sni","servername"),("fp","client-fingerprint")] {
        if !text(&source,from).is_empty() { node[to] = source[from].clone(); }
    }
    if node.get("servername").is_none() && !text(&source,"host").is_empty() { node["servername"] = source["host"].clone(); }
    if !text(&source,"alpn").is_empty() { node["alpn"] = json!(text(&source,"alpn").split(',').collect::<Vec<_>>()); }
    match text(&source,"net") {
        "" | "tcp" | "raw" => {}
        "ws" => { node["network"] = json!("ws"); node["ws-opts"] = json!({"path":source["path"],"headers":{"Host":source["host"]}}); }
        "grpc" => { node["network"] = json!("grpc"); node["grpc-opts"] = json!({"grpc-service-name":source["path"]}); }
        "http" | "h2" => { node["network"] = json!("h2"); node["h2-opts"] = json!({"path":source["path"],"host":[source["host"]]}); }
        "httpupgrade" => { node["network"] = json!("httpupgrade"); node["httpupgrade-opts"] = json!({"path":source["path"],"host":source["host"]}); }
        network => return Err(problem(format!("Транспорт VMess {network} требуется импортировать в Xray JSON."))),
    }
    Ok(node)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_happ_protocols_and_base64_containers() {
        let vmess = STANDARD.encode(json!({"v":"2","ps":"VMess","add":"example.test","port":"443",
            "id":"00000000-0000-4000-8000-000000000001","aid":"0","net":"ws","host":"example.test","path":"/ws","tls":"tls"}).to_string());
        let ss = URL_SAFE_NO_PAD.encode("aes-128-gcm:password");
        let socks = STANDARD.encode("user:password@example.test:1080");
        let links = format!("vless://00000000-0000-4000-8000-000000000001@example.test:443?security=tls&node_id=123#VLESS\nvmess://{vmess}\nss://{ss}@example.test:8388#SS\nsocks://{socks}#SOCKS\ntrojan://secret%3Apass@example.test:443#Trojan\nhy2://user:pass@example.test:443?obfs=salamander&obfs-password=secret&mport=443,5000-5010&mportHopInt=30#Hysteria");
        let direct = Profile::parse(&links).unwrap();
        assert_eq!(direct.servers().len(),6);
        assert_eq!(direct.servers()[4]["password"],"secret:pass");
        assert_eq!(direct.servers()[5]["password"],"user:pass");
        assert_eq!(direct.servers()[5]["ports"],"443,5000-5010");
        for encoded in [STANDARD.encode(&links),URL_SAFE_NO_PAD.encode(&links),format!("base64:{}",STANDARD.encode(&links))] {
            assert_eq!(Profile::parse(&encoded).unwrap().data,direct.data);
        }
        let xray = json!([{"remarks":"Native","outbounds":[{"protocol":"freedom"}]}]).to_string();
        assert_eq!(Profile::parse(&STANDARD.encode(&xray)).unwrap().servers().len(),1);
    }

    #[test]
    fn imports_native_singbox_outbounds_and_keeps_detours() {
        let profile = Profile::parse(&json!({"outbounds":[
            {"type":"selector","tag":"proxy","outbounds":["trojan"]},
            {"type":"trojan","tag":"trojan","server":"example.test","server_port":443,"password":"test","detour":"bridge"},
            {"type":"socks","tag":"bridge","server":"127.0.0.1","server_port":1080},
            {"type":"direct","tag":"direct"}]}).to_string()).unwrap();
        assert_eq!(profile.servers().len(),2);
        assert_eq!(profile.data["morphocyte-sing-box"][0][1]["detour"],"bridge");
        assert!(profile.servers()[0].get("sing-box-outbounds").is_none());
    }

    #[test]
    fn preserves_password_punctuation_and_normalizes_provider_titles() {
        assert_eq!(decoded_text("a%26b%3Dc%2B%3D"),"a&b=c+=");
        assert_eq!(decoded_text("a&b=c+="),"a&b=c+=");
        let value = parse_link("socks://user:a%26b%3Dc%2B%3D@example.test:1080#test").unwrap();
        assert_eq!(value["password"],"a&b=c+=");
        let profile = Profile::parse(&json!([{"remarks":"long".repeat(100),"outbounds":[{"protocol":"freedom"}]}]).to_string()).unwrap();
        assert!(text(profile.servers()[0],"name").len()<=256);
    }
}
