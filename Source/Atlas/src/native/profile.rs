use super::{Result, problem};
use base64::{Engine, engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD}};
use serde_json::{Value, json};
use std::{collections::HashSet, path::Path};
use url::Url;

pub(crate) const MAX_PROFILE: usize = crate::ipc::MAX_PROFILE_BYTES;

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
        if input.lines().map(str::trim).find(|line|!line.is_empty()&&!line.starts_with(['#',';']))
            .is_some_and(|head|head.eq_ignore_ascii_case("[interface]")) {
            let (node,dns)=parse_wireguard_config(input)?;
            let mut profile=Self::from_nodes(vec![node])?;
            if !dns.is_empty() {profile["dns"]=json!({"nameserver":dns});}
            return Self::parse_nested(&profile.to_string(),depth+1);
        }
        let body = input.starts_with('#').then(|| input.lines().filter(|line| !line.trim_start().starts_with('#')).collect::<Vec<_>>().join("\n"));
        let packed = body.as_deref().unwrap_or(input);
        let packed = if packed.get(..7).is_some_and(|prefix| prefix.eq_ignore_ascii_case("base64:")) { &packed[7..] } else { packed };
        if let Some(decoded) = decode_base64(packed) {
            return Self::parse_nested(&decoded, depth + 1);
        }
        let mut sing_sources = Vec::new();
        let mut data = if let Ok(value) = serde_json::from_str::<Value>(body.as_deref().unwrap_or(input)) {
            if let Some(inner) = value.as_str() { return Self::parse_nested(inner, depth + 1); }
            if let Some(servers)=value["servers"].as_array() {
                let mut nodes=Vec::new();
                for (index,server) in servers.iter().enumerate() {
                    let mut node=json!({"name":server["remarks"].as_str().map(str::to_owned).unwrap_or_else(||format!("Shadowsocks {}",index+1)),
                        "type":"ss","server":server["server"],"port":server["server_port"],"cipher":server["method"],"password":server["password"]});
                    for key in ["plugin","plugin_opts"] {if let Some(value)=server.get(key){node[key.replace('_',"-")]=value.clone();}}
                    nodes.push(node);
                }
                Self::from_nodes(nodes)?
            } else if value.get("proxies").is_some() {
                value
            } else {
                let entries = value.as_array().map_or(std::slice::from_ref(&value), Vec::as_slice);
                let mut nodes = Vec::new();
                for (index, entry) in entries.iter().enumerate() {
                    if !entry.is_object() || (list(entry, "outbounds").is_empty() && list(entry,"endpoints").is_empty()) {
                        return Err(problem("JSON не содержит профиля Xray."));
                    }
                    if list(entry, "outbounds").iter().all(|node| node.get("type").is_some()) {
                        let source = sing_sources.len();
                        let combined=list(entry,"outbounds").iter().chain(list(entry,"endpoints")).cloned().collect::<Vec<_>>();
                        sing_sources.push(json!(combined));
                        for outbound in combined.iter().filter(|node| !matches!(text(node,"type"),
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
            let mut nodes = Vec::new();
            let mut routing = Value::Null;
            for line in input.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#')) {
                if line.to_ascii_lowercase().starts_with("happ://routing/") {
                    routing = super::compat::routing_command(line)?;
                } else { nodes.push(parse_link(line)?); }
            }
            let mut value = Self::from_nodes(nodes)?;
            if !routing.is_null() { value["morphocyte-routing"] = routing; }
            value
        };
        if !sing_sources.is_empty() { data["morphocyte-sing-box"] = json!(sing_sources); }
        // Invalid collections must not silently turn into empty routing rules.
        for field in ["proxies","proxy-groups","rules"] {
            if let Some(value)=data.get(field).filter(|v|!v.is_null()) {
                let entries=value.as_array().ok_or_else(||problem(format!("Поле {field} должно быть списком.")))?;
                if entries.iter().any(|entry|if field=="rules" {!entry.is_string()} else {!entry.is_object()}) {
                    return Err(problem(format!("В поле {field} есть элемент неподходящего типа.")));
                }
            }
        }
        let mut names = HashSet::new();
        for entry in list(&data, "proxies").iter().chain(list(&data, "proxy-groups")) {
            let name = text(entry, "name");
            if name.is_empty() || name.len() > 256 || name.chars().any(char::is_control)
                || matches!(name, "DIRECT" | "REJECT" | "REJECT-DROP" | "atlas-vpn") || !names.insert(name)
            {
                return Err(problem("Профиль содержит пустое, повторяющееся или зарезервированное имя сервера."));
            }
        }
        let mut profile=Self {data};
        super::compat::materialize(&mut profile)?;
        Ok(profile)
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

pub(super) fn decode_base64(input: &str) -> Option<String> {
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
        "tuic" => "tuic", "anytls" => "anytls", "wireguard" | "wg" => "wireguard",
        _ => return Err(problem(format!("Не поддерживается схема ссылки {scheme}. Используй Xray JSON или Clash YAML для этого протокола."))),
    };
    let name = link.fragment().map(decoded_text).unwrap_or_else(|| link.host_str().unwrap_or_default().to_owned());
    let query: std::collections::HashMap<_, _> = link.query_pairs().map(|(key, value)| (key.to_ascii_lowercase(), value)).collect();
    let opt = |key: &str| query.get(key).map(AsRef::as_ref).unwrap_or_default();
    let mut node = json!({"type":kind, "name": name, "server": link.host_str(), "port": link.port().unwrap_or(443)});
    if matches!(kind, "hysteria2" | "vless" | "trojan")
        && (["fm","pcs","extra"].iter().any(|key| query.contains_key(*key)) ||
            matches!(opt("type"),"xhttp"|"splithttp") || query.contains_key("fragment") || query.contains_key("noises")
            || (kind == "vless" && !matches!(opt("encryption"), "" | "none"))
            || (opt("type") == "grpc" && (!opt("authority").is_empty() || opt("mode") == "multi"))) {
        node["type"] = json!("xray");
        node["xray-link"] = json!(line);
        return Ok(node);
    }
    if kind == "wireguard" {
        let private=wireguard_key(&decoded_text(link.username()))?;
        let public=wireguard_key(opt("publickey"))?;
        node["private-key"]=json!(private);
        let addresses=if !opt("address").is_empty(){opt("address")}else{opt("ip")};
        node["ip"]=json!(addresses.split(',').filter(|v|!v.is_empty()).collect::<Vec<_>>());
        node["public-key"]=json!(public);
        if !opt("presharedkey").is_empty(){node["pre-shared-key"]=json!(wireguard_key(opt("presharedkey"))?);}
        if !opt("mtu").is_empty(){node["mtu"]=json!(opt("mtu").parse::<u16>().map_err(|_|problem("Некорректный MTU WireGuard."))?);}
        if !opt("reserved").is_empty(){
            let bytes=opt("reserved").split(',').map(str::parse::<u8>).collect::<std::result::Result<Vec<_>,_>>().map_err(|_|problem("Некорректный reserved WireGuard."))?;
            if bytes.len()!=3{return Err(problem("WireGuard reserved должен содержать три байта."));}node["reserved"]=json!(bytes);
        }
        return Ok(node);
    }
    if matches!(kind,"vless"|"tuic") {
        node["uuid"] = json!(decoded_text(link.username()));
        if kind=="tuic" {
            node["password"]=json!(link.password().map(decoded_text).unwrap_or_default());
            for (from,to) in [("congestion_control","congestion-controller"),("udp_relay_mode","udp-relay-mode")] {
                if !opt(from).is_empty(){node[to]=json!(opt(from));}
            }
            for key in ["udp_over_stream","zero_rtt_handshake"] {if !opt(key).is_empty(){node[key.replace('_',"-")]=json!(matches!(opt(key),"1"|"true"));}}
            if !opt("heartbeat").is_empty(){node["heartbeat"]=json!(opt("heartbeat"));}
        }
        if !opt("flow").is_empty() { node["flow"] = json!(opt("flow")); }
    } else {
        node["password"] = json!(decoded_text(link.username()) + &link.password().map(|pass| format!(":{}", decoded_text(pass))).unwrap_or_default());
    }
    let security = opt("security");
    if matches!(security, "tls" | "reality") || matches!(kind, "trojan" | "hysteria2" | "tuic" | "anytls") {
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

fn wireguard_key(value:&str)->Result<String> {
    [STANDARD,STANDARD_NO_PAD,URL_SAFE,URL_SAFE_NO_PAD].iter()
        .find_map(|codec|codec.decode(value).ok().filter(|bytes|bytes.len()==32))
        .map(|bytes|STANDARD.encode(bytes)).ok_or_else(||problem("Ключ WireGuard должен содержать 32 байта в Base64."))
}

fn parse_wireguard_config(input:&str)->Result<(Value,Vec<String>)> {
    let mut interface=serde_json::Map::new();let mut peers:Vec<serde_json::Map<String,Value>>=Vec::new();let mut section="";
    for line in input.lines().map(str::trim).filter(|line|!line.is_empty()&&!line.starts_with(['#',';'])) {
        if line.eq_ignore_ascii_case("[interface]"){section="interface";continue;}
        if line.eq_ignore_ascii_case("[peer]"){section="peer";peers.push(serde_json::Map::new());continue;}
        let (key,value)=line.split_once('=').ok_or_else(||problem("Некорректная строка WireGuard."))?;
        let key=key.trim().to_ascii_lowercase();let value=value.split_once(" #").map_or(value,|(value,_)|value).trim();
        let target=if section=="interface"{&mut interface}else{peers.last_mut().ok_or_else(||problem("В конфигурации WireGuard отсутствует секция Interface."))?};
        if section=="interface"&&matches!(key.as_str(),"address"|"dns") {
            if let Some(Value::String(previous))=target.get_mut(&key){previous.push(',');previous.push_str(value);}
            else {target.insert(key,json!(value));}
        } else if target.insert(key,json!(value)).is_some(){return Err(problem("В конфигурации WireGuard повторяется параметр."));}
    }
    let private=wireguard_key(interface.get("privatekey").and_then(Value::as_str).unwrap_or_default())?;
    let addresses=interface.get("address").and_then(Value::as_str).unwrap_or_default().split(',').map(str::trim).filter(|s|!s.is_empty()).collect::<Vec<_>>();
    if addresses.is_empty()||peers.is_empty(){return Err(problem("WireGuard требует Address и хотя бы один Peer."));}
    for key in interface.keys(){if !matches!(key.as_str(),"privatekey"|"address"|"dns"|"mtu"|"listenport"){return Err(problem("Параметр Interface WireGuard не поддерживается; команды оболочки не выполняются."));}}
    let mut converted=Vec::new();
    for peer in peers {
        for key in peer.keys(){if !matches!(key.as_str(),"publickey"|"presharedkey"|"endpoint"|"allowedips"|"persistentkeepalive"){return Err(problem("Неподдерживаемый параметр Peer WireGuard."));}}
        let get=|key|peer.get(key).and_then(Value::as_str).unwrap_or_default();
        let public=wireguard_key(get("publickey"))?;
        let endpoint=Url::parse(&format!("socks5://{}",get("endpoint"))).map_err(|_|problem("Некорректный Endpoint WireGuard."))?;
        let mut item=json!({"address":endpoint.host_str().ok_or_else(||problem("Отсутствует адрес Peer WireGuard."))?.trim_matches(['[',']']),
            "port":endpoint.port().ok_or_else(||problem("Отсутствует порт Peer WireGuard."))?,"public_key":public,
            "allowed_ips":get("allowedips").split(',').map(str::trim).filter(|s|!s.is_empty()).collect::<Vec<_>>()});
        if !get("presharedkey").is_empty(){item["pre_shared_key"]=json!(wireguard_key(get("presharedkey"))?);}
        if !get("persistentkeepalive").is_empty(){item["persistent_keepalive_interval"]=json!(get("persistentkeepalive").parse::<u16>().map_err(|_|problem("Некорректный интервал WireGuard."))?);}
        converted.push(item);
    }
    let mut node=json!({"name":"WireGuard","type":"wireguard","private-key":private,"ip":addresses,"wireguard-peers":converted});
    if let Some(mtu)=interface.get("mtu").and_then(Value::as_str){node["mtu"]=json!(mtu.parse::<u16>().map_err(|_|problem("Некорректный MTU WireGuard."))?);}
    if let Some(port)=interface.get("listenport").and_then(Value::as_str){node["listen-port"]=json!(port.parse::<u16>().map_err(|_|problem("Некорректный порт WireGuard."))?);}
    let dns=interface.get("dns").and_then(Value::as_str).unwrap_or_default().split(',').map(str::trim).filter(|s|!s.is_empty()).map(str::to_owned).collect();
    Ok((node,dns))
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
    fn provider_comments_do_not_break_json_or_encoded_subscriptions() {
        let source=json!([{"remarks":"one","outbounds":[{"protocol":"freedom"}]}]).to_string();
        let expected=Profile::parse(&source).unwrap();
        for input in [format!("#profile-title: Provider\n#announce: note\n{source}"),
            format!("#profile-title: Provider\n{}",STANDARD.encode(&source))] {
            assert_eq!(Profile::parse(&input).unwrap().data,expected.data);
        }
    }

    #[test]
    fn malformed_collections_are_rejected_without_panics_or_lost_rules() {
        let valid=json!({"proxies":[{"name":"one","type":"vless","server":"example.test","port":443,"uuid":"00000000-0000-4000-8000-000000000001"}],"rules":[]});
        for field in ["proxies","proxy-groups","rules"] {
            for value in [json!(false),json!(17),json!("bad"),json!({"unexpected":1}),json!([17])] {
                let mut input=valid.clone();input[field]=value;
                let parsed=std::panic::catch_unwind(||Profile::parse(&input.to_string()));
                assert!(parsed.is_ok(),"parser panicked for {field}");assert!(parsed.unwrap().is_err(),"invalid {field} was accepted");
            }
        }
        let mut seed=0x5ca1ab1eu32;
        let alphabet=b"{}[]:\"'#,|&*abc0123- /?\n\t";
        for length in 0..192 {
            let input=(0..length).map(|_|{seed=seed.wrapping_mul(1664525).wrapping_add(1013904223);alphabet[seed as usize%alphabet.len()] as char}).collect::<String>();
            assert!(std::panic::catch_unwind(||Profile::parse(&input)).is_ok());
        }
    }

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

#[cfg(test)]
mod extended_import_tests {
    use super::*;
    #[test]
    fn additional_links_configs_and_sip008_roundtrip_without_password_loss() {
        let key=STANDARD.encode([1u8;32]);
        let url_key=URL_SAFE_NO_PAD.encode([255u8;32]);assert_eq!(wireguard_key(&url_key).unwrap(),STANDARD.encode([255u8;32]));
        let tuic=Profile::parse("tuic://00000000-0000-4000-8000-000000000001:p%3Aa%2Bb@example.test:443?congestion_control=bbr&udp_relay_mode=quic&alpn=h3#TUIC").unwrap();
        assert_eq!(tuic.servers()[0]["password"],"p:a+b");assert_eq!(tuic.servers()[0]["uuid"],"00000000-0000-4000-8000-000000000001");
        let anytls=Profile::parse("anytls://a%3Ab%26c%2B%3D@example.test:443?sni=tls.example#AnyTLS").unwrap();assert_eq!(anytls.servers()[0]["password"],"a:b&c+=");
        let wg=Profile::parse(&format!("wireguard://{key}@example.test:51820?publickey={}&address=10.10.0.2%2F32&reserved=1%2C2%2C3#WG",url::form_urlencoded::byte_serialize(key.as_bytes()).collect::<String>())).unwrap();
        assert_eq!(wg.servers()[0]["reserved"],json!([1,2,3]));
        let ini=format!("[Interface]\nPrivateKey = {key}\nAddress = 10.10.0.2/32, fd00::2/128\nDNS = 1.1.1.1\nMTU = 1280\n[Peer]\nPublicKey = {key}\nEndpoint = [::1]:51820\nAllowedIPs = 0.0.0.0/0, ::/0\nPersistentKeepalive = 25");
        let wg_ini=Profile::parse(&ini).unwrap();assert_eq!(wg_ini.servers()[0]["wireguard-peers"][0]["address"],"::1");
        let ss=Profile::parse(&json!({"version":1,"servers":[{"remarks":"SS","server":"example.test","server_port":443,"method":"aes-128-gcm","password":"a:b+=","plugin":"obfs-local","plugin_opts":"obfs=http"}]}).to_string()).unwrap();
        assert_eq!(ss.servers()[0]["password"],"a:b+=");assert_eq!(ss.servers()[0]["plugin-opts"],"obfs=http");
        for profile in [tuic,anytls,wg,wg_ini,ss] {assert_eq!(Profile::parse(&serde_yaml_ng::to_string(&profile.data).unwrap()).unwrap().data,profile.data);}
        assert!(Profile::parse("[Interface]\nAddress=10.0.0.2/32\n[Peer]\nEndpoint=example.test:51820").is_err());
        assert!(Profile::parse(&format!("{ini}\nPostUp = run something")).is_err());
        assert!(Profile::parse("wireguard://bad@example.test:51820?publickey=bad&address=10.0.0.1/32").is_err());
    }
}

#[cfg(test)]
mod endpoint_import_tests {
    use super::*;
    #[test]
    fn endpoint_only_and_combined_sing_box_profiles_keep_wireguard_nodes() {
        let endpoint=json!({"type":"wireguard","tag":"WG","system":false,"address":["10.0.0.2/32"],"private_key":STANDARD.encode([1;32]),"peers":[{"address":"127.0.0.1","port":51820,"public_key":STANDARD.encode([1;32]),"allowed_ips":["0.0.0.0/0"]}]});
        for outbounds in [json!([]),json!([{"type":"direct","tag":"direct"}])] {
            let profile=Profile::parse(&json!({"outbounds":outbounds,"endpoints":[endpoint]}).to_string()).unwrap();
            assert_eq!(profile.servers().len(),1);assert_eq!(profile.servers()[0]["sing-box-type"],"wireguard");
            assert!(profile.data["morphocyte-sing-box"][0].as_array().unwrap().iter().any(|node|node["type"]=="wireguard"));
        }
    }
}

#[cfg(test)]
mod repeated_audit_wireguard_tests {
    use super::*;
    #[test]
    fn comments_and_repeated_interface_lists_are_valid_wireguard_configs() {
        let key=STANDARD.encode([1u8;32]);
        let raw=format!("# provider profile\n; user comment\n\n[Interface]\nPrivateKey={key}\nAddress=10.10.0.2\nAddress=fd00::2\nDNS=1.1.1.1\nDNS=8.8.8.8\n[Peer]\nPublicKey={key}\nEndpoint=127.0.0.1:51820\nAllowedIPs=0.0.0.0/0,::/0");
        let profile=Profile::parse(&raw).unwrap();assert_eq!(profile.servers()[0]["ip"],json!(["10.10.0.2","fd00::2"]));assert_eq!(profile.data["dns"]["nameserver"],json!(["1.1.1.1","8.8.8.8"]));
        assert!(Profile::parse(&raw.replace("Address=10.10.0.2",&format!("PrivateKey={key}\nAddress=10.10.0.2"))).is_err(),"repeated private keys remain invalid");
    }
}
