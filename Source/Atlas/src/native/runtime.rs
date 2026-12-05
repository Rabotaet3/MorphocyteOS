use super::{Result, problem, random_token, http_agent, socket_exhausted};
use super::profile::{Profile, decoded_text, is_section, list, text};
use super::speed::{self, Channel};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, BufRead, BufReader, Read},
    net::{SocketAddr, TcpListener, TcpStream},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, atomic::{AtomicBool, Ordering}},
    thread,
    time::{Duration, Instant},
};
use std::os::windows::io::OwnedHandle;

const NO_WINDOW: u32 = 0x0800_0000;
const XRAY_PROBE_USER: &str = "morphocyte-ping";
const PROBE_SITES: [(&str, &str); 3] = [("www.gstatic.com", "/generate_204"),
    ("cp.cloudflare.com", "/generate_204"), ("example.com", "/")];

pub(crate) struct Engine {
    _job: OwnedHandle,
    child: Child,
    name: String,
}

impl Drop for Engine {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) { let _ = self.child.kill(); }
        let _ = self.child.wait();
    }
}

pub(crate) struct Session {
    engines: Vec<Engine>,
    directory: PathBuf,
    controller: Controller,
    speed: Option<Channel>,
    probe: Option<Arc<Probe>>,
    uplink: Option<String>,
}

#[derive(Clone)]
pub(crate) struct Controller {
    port: u16,
    secret: String,
    agent: ureq::Agent,
}

pub(crate) struct Probe {
    port: u16,
    password: String,
    users: BTreeMap<String, String>,
    bridges: BTreeMap<String, ProbeBridge>,
}

// Probe-only full profiles share the coordinator, but start their own Xray
// only while a worker is measuring them. A large subscription therefore does
// not keep an Xray process alive for every server.
struct ProbeBridge {
    executable: PathBuf,
    config: PathBuf,
    address: SocketAddr,
}

impl ProbeBridge {
    fn start(&self, stopped: Option<&AtomicBool>) -> Result<Engine> {
        let mut engine = spawn(&self.executable, &["run", "-config"], &self.config)?;
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if stopped.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return Err(io::Error::from(io::ErrorKind::Interrupted).into());
            }
            if let Some(status) = engine.child.try_wait()? {
                return Err(problem(format!("{} завершился при проверке VPN ({}).",
                    engine.name, status.code().unwrap_or_default())));
            }
            match TcpStream::connect_timeout(&self.address, Duration::from_millis(20)) {
                Ok(_) => return Ok(engine),
                Err(error) if socket_exhausted(&error) => return Err(error.into()),
                Err(_) => {}
            }
            if Instant::now() >= deadline { return Err(problem("Xray не открыл локальный порт для проверки.")); }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

#[derive(Debug)]
pub(crate) struct ProbeUnavailable;

impl std::fmt::Display for ProbeUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Проверочные сайты не ответили на HTTPS GET через выбранный сервер.")
    }
}

impl std::error::Error for ProbeUnavailable {}

impl Probe {
    pub(crate) fn contains(&self, tag: &str) -> bool { self.users.contains_key(tag) }

    pub(crate) fn latency(&self, tag: &str, stopped: Option<&AtomicBool>) -> Result<i64> {
        if stopped.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(io::Error::from(io::ErrorKind::Interrupted).into());
        }
        let user = self.users.get(tag).ok_or_else(|| problem("Профиль сервера отсутствует в ядре."))?;
        let _bridge = self.bridges.get(tag).map(|bridge| bridge.start(stopped)).transpose()?;
        let proxy = ureq::Proxy::new(&format!("http://{user}:{}@127.0.0.1:{}", self.password, self.port))?;
        let agent = ureq::Agent::new_with_config(ureq::config::Config::builder()
            .proxy(Some(proxy)).max_redirects(0).max_idle_connections(0)
            .tls_config(ureq::tls::TlsConfig::builder().provider(ureq::tls::TlsProvider::NativeTls)
                .root_certs(ureq::tls::RootCerts::PlatformVerifier).build()).build());
        let deadline = Instant::now() + Duration::from_secs(8);
        for (host, path) in PROBE_SITES {
            if stopped.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return Err(io::Error::from(io::ErrorKind::Interrupted).into());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() { break; }
            let start = Instant::now();
            match agent.get(format!("https://{host}{path}")).config()
                .timeout_global(Some(remaining.min(Duration::from_secs(4)))).build()
                .header("Cache-Control", "no-cache").call() {
                Ok(response) if response.status().is_success() => return Ok(start.elapsed().as_millis() as i64),
                Err(error) if socket_exhausted(&error) || matches!(&error, ureq::Error::Io(cause)
                    if cause.kind() == io::ErrorKind::ConnectionRefused) => return Err(error.into()),
                #[cfg(test)]
                Err(error) if std::env::var_os("ATLAS_LIVE_DIAGNOSTICS").is_some() => {
                    eprintln!("{tag} {host}: {error}");
                }
                _ => {}
            }
        }
        Err(ProbeUnavailable.into())
    }

    fn append_routes(&self, inbounds: &mut Vec<Value>, rules: &mut Vec<Value>, probe_routes: &BTreeMap<String, String>) {
        let accounts = self.users.values().map(|user| json!({"username":user,"password":self.password})).collect::<Vec<_>>();
        inbounds.push(json!({"type":"http","tag":"atlas-probe","listen":"127.0.0.1","listen_port":self.port,"users":accounts}));
        let domains = PROBE_SITES.map(|(host, _)| host);
        for (tag, user) in &self.users {
            rules.push(json!({"inbound":["atlas-probe"],"auth_user":[user],"domain":domains,"port":[443],
                "action":"route","outbound":probe_routes.get(tag).unwrap_or(tag)}));
        }
        rules.push(json!({"inbound":["atlas-probe"],"action":"reject"}));
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.engines.clear();
        if let Ok(entries) = fs::read_dir(&self.directory) {
            for entry in entries.flatten().filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file())) {
                let _ = fs::remove_file(entry.path());
            }
        }
        let _ = fs::remove_dir(&self.directory);
    }
}

fn bind_port() -> Result<TcpListener> { Ok(TcpListener::bind(("127.0.0.1", 0))?) }
fn port(listener: &TcpListener) -> Result<u16> { Ok(listener.local_addr()?.port()) }

enum LocalPorts {
    Live(Vec<TcpListener>),
    Validation(u16),
}

impl LocalPorts {
    fn reserve(&mut self) -> Result<u16> {
        match self {
            Self::Live(listeners) => {
                let listener = bind_port()?;
                let number = port(&listener)?;
                listeners.push(listener);
                Ok(number)
            }
            Self::Validation(next) => {
                let number = *next;
                *next = number.checked_add(1).ok_or_else(|| problem("Слишком много локальных входов в профиле."))?;
                Ok(number)
            }
        }
    }
}

fn xray_guard(value: &Value) -> Result<()> {
    match value {
        Value::Object(entries) => for (name, member) in entries {
            if matches!(name.as_str(), "certificateFile" | "keyFile" | "masterKeyLog" | "webhook" | "script" |
                "api" | "reverse" | "metrics")
            {
                return Err(problem("В JSON Xray есть неподдерживаемые управляющие параметры."));
            }
            xray_guard(member)?;
        },
        Value::Array(entries) => for member in entries { xray_guard(member)?; },
        Value::String(value) if value.trim_start_matches('!').to_ascii_lowercase().starts_with("ext:") =>
            return Err(problem("Внешние файлы в профиле Xray не поддерживаются.")),
        _ => {}
    }
    Ok(())
}

fn xray_listener(port: u16, pass: &str, tag: &str) -> Value {
    json!({"tag":tag, "listen":"127.0.0.1", "port":port, "protocol":"socks",
        "settings":{"auth":"password","accounts":[{"user":"morphocyte","pass":pass}],"udp":true,"ip":"127.0.0.1"}})
}

fn xray_link(source: &str) -> Result<Value> {
    let invalid = || problem("Некорректные или неподдерживаемые параметры ссылки Xray.");
    let url = url::Url::parse(source).map_err(|_| invalid())?;
    let hysteria = matches!(url.scheme(), "hysteria2" | "hy2");
    let trojan = url.scheme() == "trojan";
    if !hysteria && !trojan && url.scheme() != "vless" { return Err(invalid()); }
    let host = url.host_str().ok_or_else(invalid)?.trim_matches(['[',']']);
    let port = url.port().unwrap_or(443);
    let identity = decoded_text(url.username()) + &url.password().map(|pass| format!(":{}", decoded_text(pass))).unwrap_or_default();
    if identity.is_empty() || identity.chars().any(char::is_control) { return Err(invalid()); }
    let mut options = std::collections::HashMap::new();
    for (key, value) in url.query_pairs() {
        if options.insert(key.to_ascii_lowercase(), value).is_some() { return Err(invalid()); }
    }
    let get = |key: &str| options.get(key).map_or("", AsRef::as_ref);
    let default = |key: &str, fallback| options.get(key).map_or(fallback, AsRef::as_ref);
    let network = if hysteria { "hysteria" } else { default("type","tcp") };
    if !matches!(network,"tcp"|"raw"|"ws"|"grpc"|"httpupgrade"|"xhttp"|"splithttp"|"hysteria") { return Err(invalid()); }
    let security = if hysteria { "tls" } else { default("security",if trojan { "tls" } else { "none" }) };
    if !matches!(security,"none"|"tls"|"reality") || !matches!(default("encryption","none"),"none") {
        return Err(invalid());
    }
    let mut stream = json!({"network":network, "security":security});
    let (protocol, settings) = if hysteria {
        stream["hysteriaSettings"] = json!({"version":2,"auth":identity});
        ("hysteria",json!({"version":2,"address":host,"port":port}))
    } else if trojan {
        ("trojan",json!({"servers":[{"address":host,"port":port,"password":identity}]}))
    } else {
        ("vless",json!({"vnext":[{"address":host,"port":port,"users":[{"id":identity,"encryption":"none","flow":get("flow")}]}]}))
    };
    if security != "none" {
        let mut tls = json!({"serverName":default("sni",host)});
        if !hysteria || options.contains_key("fp") { tls["fingerprint"] = json!(default("fp","chrome")); }
        if !get("alpn").is_empty() { tls["alpn"] = json!(get("alpn").split(',').collect::<Vec<_>>()); }
        if security == "tls" {
            tls["allowInsecure"] = json!(["insecure","allowinsecure"].iter().any(|key| matches!(get(key),"1"|"true")));
            if let Some(pin) = options.get("pcs") {
                if pin.len() != 64 || !pin.bytes().all(|byte| byte.is_ascii_hexdigit()) { return Err(invalid()); }
                tls["pinnedPeerCertSha256"] = json!(pin);
            }
            stream["tlsSettings"] = tls;
        } else {
            if options.contains_key("pcs") || options.contains_key("alpn") { return Err(invalid()); }
            tls["publicKey"] = json!(get("pbk"));
            tls["shortId"] = json!(get("sid"));
            stream["realitySettings"] = tls;
        }
    } else if options.contains_key("pcs") { return Err(invalid()); }
    if let Some(value) = options.get("fm") {
        let mask: Value = serde_json::from_str(value).map_err(|_| invalid())?;
        let object = mask.as_object().ok_or_else(invalid)?;
        if object.keys().any(|key| !matches!(key.as_str(),"tcp"|"udp"|"quicParams")) { return Err(invalid()); }
        xray_guard(&mask)?;
        stream["finalmask"] = mask;
    }
    if hysteria && !get("obfs").is_empty() {
        if get("obfs") != "salamander" || get("obfs-password").is_empty() { return Err(invalid()); }
        if stream.get("finalmask").is_none() { stream["finalmask"] = json!({}); }
        if stream["finalmask"].get("udp").is_none() { stream["finalmask"]["udp"] = json!([]); }
        stream["finalmask"]["udp"].as_array_mut().ok_or_else(invalid)?
            .push(json!({"type":"salamander","settings":{"password":get("obfs-password")}}));
    }
    match network {
        "xhttp" | "splithttp" => {
            let mut transport = json!({"host":get("host"),"path":default("path","/"),"mode":default("mode","auto")});
            if let Some(extra) = options.get("extra") {
                transport["extra"] = serde_json::from_str(extra).map_err(|_| invalid())?;
                xray_guard(&transport["extra"])?;
            }
            stream["xhttpSettings"] = transport;
        }
        "grpc" => stream["grpcSettings"] = json!({"serviceName":get("servicename"),"multiMode":get("mode")=="multi"}),
        "ws" | "httpupgrade" => {
            let key = if network == "ws" { "wsSettings" } else { "httpupgradeSettings" };
            stream[key] = json!({"host":get("host"),"path":default("path","/")});
        }
        _ => {}
    }
    if options.contains_key("extra") && !matches!(network,"xhttp"|"splithttp") { return Err(invalid()); }
    let mut outbound = json!({"protocol":protocol,"streamSettings":stream,"settings":settings});
    if !get("noises").is_empty() {
        if get("fragment").is_empty() { return Err(invalid()); }
        let pieces = get("noises").split(',').collect::<Vec<_>>();
        if !(3..=4).contains(&pieces.len()) || !matches!(pieces[0],"rand"|"str"|"hex"|"base64") { return Err(invalid()); }
        outbound["morphocyte-noises"] = json!([{"type":pieces[0],"packet":pieces[1],"delay":pieces[2],
            "applyTo":pieces.get(3).copied().unwrap_or("ip")}]);
    }
    if !get("fragment").is_empty() {
        let pieces = get("fragment").split(',').collect::<Vec<_>>();
        if pieces.len() < 3 || pieces.len() > 4 { return Err(invalid()); }
        let mut fragment = json!({"length":pieces[0],"interval":pieces[1],"packets":pieces[2]});
        if let Some(max) = pieces.get(3) { fragment["maxSplit"] = json!(max.parse::<u64>().map_err(|_| invalid())?); }
        outbound["morphocyte-fragment"] = fragment;
    }
    Ok(outbound)
}

pub(super) fn xray_peer(protocol: &str) -> bool {
    matches!(protocol, "vless" | "vmess" | "trojan" | "shadowsocks" | "socks" | "http"
        | "hysteria" | "wireguard" | "masque")
}

fn check_xray_protocol(protocol: &str) -> Result<()> {
    if protocol.is_empty() || protocol.len() > 32 || !protocol.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-') {
        return Err(problem("Некорректный тип выхода в JSON Xray."));
    }
    // The bundled core validates the protocol and its options. Keeping another
    // allowlist here made valid subscriptions depend on application updates.
    Ok(())
}

fn xray_full(mut value: Value, port: u16, pass: &str) -> Result<Value> {
    xray_guard(&value)?;
    if !value.is_object() || list(&value, "outbounds").is_empty() {
        return Err(problem("Полный профиль Xray не содержит поддерживаемой группы подключений."));
    }
    for node in value["outbounds"].as_array_mut().expect("checked outbounds") {
        let protocol = text(node, "protocol").to_ascii_lowercase();
        check_xray_protocol(&protocol)?;
        node["protocol"] = json!(protocol);
    }

    // Loopback re-enters the dispatcher with its configured inboundTag. It
    // needs the routing rules bearing that tag, but no listening socket.
    let inbounds = list(&value, "inbounds");
    let internal_tags: BTreeSet<_> = list(&value, "outbounds").iter()
        .filter(|node| text(node, "protocol") == "loopback")
        .filter_map(|node| node["settings"]["inboundTag"].as_str())
        .collect();
    let entry = ["socks", "mixed", "http", "tun", "dokodemo-door", "tunnel"].iter().find_map(|kind|
        inbounds.iter().find(|node| text(node, "protocol").eq_ignore_ascii_case(kind)
            && !internal_tags.contains(text(node, "tag"))));
    let name = match entry.map(|node| text(node, "tag")).filter(|tag| !tag.is_empty()) {
        Some(tag) => tag.to_owned(),
        None => format!("morphocyte-in-{}", random_token()?),
    };
    let mut inbound = xray_listener(port, pass, &name);
    if let Some(sniffing) = entry.and_then(|node| node.get("sniffing")) {
        inbound["sniffing"] = sniffing.clone();
    }
    value["inbounds"] = json!([inbound]);
    if let Some(rules) = value.get_mut("routing").and_then(|routing| routing.get_mut("rules")).and_then(Value::as_array_mut) {
        for rule in rules {
            if let Some(addresses) = rule.get_mut("ip").and_then(Value::as_array_mut) {
                const PRIVATE: [&str; 18] = ["0.0.0.0/8","10.0.0.0/8","100.64.0.0/10","127.0.0.0/8",
                    "169.254.0.0/16","172.16.0.0/12","192.0.0.0/24","192.0.2.0/24","192.88.99.0/24","192.168.0.0/16",
                    "198.18.0.0/15","198.51.100.0/24","203.0.113.0/24","224.0.0.0/3","::/127","fc00::/7","fe80::/10","ff00::/8"];
                *addresses = addresses.iter().flat_map(|item| {
                    if item == "geoip:private" { PRIVATE.into_iter().map(|range| json!(range)).collect() }
                    else { vec![item.clone()] }
                }).collect();
            }
        }
    }
    let object = value.as_object_mut().expect("validated object");
    for key in ["remarks", "meta", "stats"] { object.remove(key); }
    value["log"] = json!({"loglevel":"none"});
    Ok(value)
}

fn add_xray_probe_route(config: &mut Value, password: &str) -> bool {
    if !list(&config["routing"], "balancers").is_empty() { return false; }
    let mut peers = list(config, "outbounds").iter()
        .filter(|node| xray_peer(text(node, "protocol")));
    let Some(peer) = peers.next() else { return false; };
    let tag = text(peer, "tag").to_owned();
    if tag.is_empty() || peers.next().is_some() { return false; }

    let inbound = config["inbounds"][0]["tag"].clone();
    if config.get("routing").is_none() { config["routing"] = json!({}); }
    if !config["routing"].is_object() { return false; }
    if config["routing"].get("rules").is_none() { config["routing"]["rules"] = json!([]); }
    let Some(rules) = config["routing"]["rules"].as_array_mut() else { return false; };
    rules.insert(0, json!({"type":"field","inboundTag":[inbound],"user":[XRAY_PROBE_USER],"outboundTag":tag}));
    config["inbounds"][0]["settings"]["accounts"].as_array_mut().expect("generated SOCKS accounts")
        .push(json!({"user":XRAY_PROBE_USER,"pass":password}));
    true
}

fn configure_xray_dns(config: &mut Value, dns_port: u16, uplink: Option<&str>) -> Result<()> {
    if config.get("dns").is_none() {
        config["dns"] = json!({"servers":[format!("tcp+local://127.0.0.1:{dns_port}")],"queryStrategy":"UseIP"});
    }
    let outbounds = config["outbounds"].as_array_mut().ok_or_else(|| problem("Неверный список выходов Xray."))?;
    for node in outbounds {
        let proxy = xray_peer(text(node, "protocol"));
        let direct = matches!(text(node, "protocol"), "freedom" | "direct") && uplink.is_some();
        if !proxy && !direct { continue; }
        if node.get("streamSettings").is_none() { node["streamSettings"] = json!({}); }
        let stream = node["streamSettings"].as_object_mut().ok_or_else(|| problem("Некорректный транспорт Xray."))?;
        let socket = stream.entry("sockopt").or_insert_with(|| json!({})).as_object_mut()
            .ok_or_else(|| problem("Некорректные параметры сокета Xray."))?;
        if proxy { socket.entry("domainStrategy").or_insert_with(|| json!("ForceIP")); }
        if let Some(interface) = uplink { socket.entry("interface").or_insert_with(|| json!(interface)); }
    }
    Ok(())
}

fn xray_egress_rule(executable: &Path) -> Value {
    let canonical = executable.canonicalize().unwrap_or_else(|_| executable.to_owned());
    let path = canonical.to_string_lossy();
    let windows_path = path.strip_prefix(r"\\?\UNC\").map(|path| format!(r"\\{path}"));
    let path = windows_path.as_deref().unwrap_or_else(|| path.strip_prefix(r"\\?\").unwrap_or(&path));
    let mut pattern = String::from("(?i)^");
    for ch in path.chars() {
        if r"\.+*?()|[]{}^$".contains(ch) { pattern.push('\\'); }
        pattern.push(ch);
    }
    pattern.push('$');
    json!({"inbound":["atlas-tun"],"process_path_regex":[pattern],"action":"route","outbound":"DIRECT"})
}

fn sing_proxy(node: &Value) -> Result<Value> {
    let input = text(node, "type");
    let kind = match input {
        "socks5" => "socks", "ss" => "shadowsocks",
        "vless" | "vmess" | "trojan" | "http" | "direct" | "hysteria2" => input,
        _ => return Err(problem(format!("Неподдерживаемый тип VPN-профиля: {input}."))),
    };
    let mut output = json!({"type":kind,"tag":node["name"]});
    if kind == "direct" { return Ok(output); }
    let port = node["port"].as_f64().or_else(|| text(node, "port").parse().ok())
        .filter(|number| number.fract() == 0.0 && (1.0..=65535.0).contains(number))
        .ok_or_else(|| problem(format!("Профиль {kind} содержит некорректный порт VPN-сервера.")))? as u16;
    let address = match &node["server"] {
        Value::String(address) if !address.is_empty() => address.clone(),
        Value::Number(address) if address.as_u64().is_some() => address.to_string(),
        _ => return Err(problem("В профиле отсутствует адрес VPN-сервера.")),
    };
    output["server"] = json!(address);
    output["server_port"] = json!(port);
    for (key, alias) in [("password","password"),("username","username"),("uuid","uuid"),("flow","flow"),("packet-encoding","packet_encoding")] {
        if let Some(value) = node.get(key).filter(|value| !value.is_null()) { output[alias] = value.clone(); }
    }
    if kind == "socks" { output["version"] = json!("5"); }
    if kind == "shadowsocks" {
        output["method"] = node["cipher"].clone();
        for key in ["plugin", "plugin-opts"] {
            if let Some(value) = node.get(key) { output[key.replace('-', "_")] = value.clone(); }
        }
    }
    if kind == "vmess" {
        output["alter_id"] = json!(node["alterId"].as_u64().unwrap_or(0));
        output["security"] = json!(node["security"].as_str().or(node["cipher"].as_str()).unwrap_or("auto"));
    }
    if kind == "hysteria2" && !text(node, "obfs").is_empty() {
        output["obfs"] = json!({"type":node["obfs"], "password":node["obfs-password"]});
    }
    if kind == "hysteria2" && !text(node,"ports").is_empty() {
        output["server_ports"] = json!(text(node,"ports").split(',').map(|range| {
            let range = range.trim().replace('-', ":");
            if range.contains(':') { range } else { format!("{range}:{range}") }
        }).collect::<Vec<_>>());
        output.as_object_mut().expect("outbound").remove("server_port");
        if let Some(seconds) = node["hop-interval"].as_u64().or_else(|| text(node,"hop-interval").parse().ok()) {
            output["hop_interval"] = json!(format!("{seconds}s"));
        }
    }
    if node["tls"] == true || matches!(kind, "trojan" | "hysteria2") {
        let mut tls = json!({"enabled":true,"insecure":node["skip-cert-verify"] == true});
        if let Some(host) = node["servername"].as_str().or(node["sni"].as_str()) { tls["server_name"] = json!(host); }
        if node["alpn"].is_array() { tls["alpn"] = node["alpn"].clone(); }
        if let Some(fingerprint) = node["client-fingerprint"].as_str() {
            tls["utls"] = json!({"enabled":true,"fingerprint":fingerprint});
        }
        if let Some(reality) = node.get("reality-opts") {
            tls["reality"] = json!({"enabled":true,"public_key":reality["public-key"],"short_id":reality["short-id"]});
        }
        output["tls"] = tls;
    }
    match text(node, "network") {
        "" | "tcp" | "raw" => {}
        "ws" => {
            let options = &node["ws-opts"];
            let mut transport = json!({"type":"ws","path":options["path"].as_str().unwrap_or("/")});
            if options.get("headers").is_some() { transport["headers"] = options["headers"].clone(); }
            if let Some(length) = options["max-early-data"].as_u64().filter(|length| *length > 0) {
                transport["max_early_data"] = json!(length);
                transport["early_data_header_name"] = json!(options["early-data-header-name"].as_str().unwrap_or("Sec-WebSocket-Protocol"));
            }
            output["transport"] = transport;
        }
        "grpc" => output["transport"] = json!({"type":"grpc","service_name":text(&node["grpc-opts"], "grpc-service-name")}),
        "h2" | "http" => output["transport"] = json!({"type":"http","path":text(&node["h2-opts"],"path"),"host":node["h2-opts"]["host"]}),
        "httpupgrade" => output["transport"] = json!({"type":"httpupgrade","path":text(&node["httpupgrade-opts"],"path"),"host":text(&node["httpupgrade-opts"],"host")}),
        _ => return Err(problem("Транспорт профиля пока требуется запускать через JSON Xray.")),
    }
    Ok(output)
}

fn sing_native(node: &Value, profile: &Profile, prefix: &str) -> Result<Vec<Value>> {
    let index = node["sing-box-source"].as_u64().and_then(|index| usize::try_from(index).ok())
        .ok_or_else(|| problem("Не найден источник подключения sing-box."))?;
    let source = profile.data["morphocyte-sing-box"][index].as_array()
        .ok_or_else(|| problem("Не найден источник подключения sing-box."))?;
    let selected = text(node,"sing-box-tag");
    let mut needed = vec![selected];
    let mut visited = BTreeSet::new();
    let mut result = Vec::new();
    while let Some(tag) = needed.pop() {
        if !visited.insert(tag) { continue; }
        let value = source.iter().find(|value| text(value,"tag") == tag)
            .ok_or_else(|| problem("Выход sing-box ссылается на отсутствующее подключение."))?;
        let mut output = value.clone();
        let name = |tag: &str| if tag == selected { text(node,"name").to_owned() } else { format!("{prefix}{tag}") };
        output["tag"] = json!(name(tag));
        if let Some(detour) = value["detour"].as_str() {
            needed.push(detour);
            output["detour"] = json!(name(detour));
        }
        if !list(value,"outbounds").is_empty() {
            let mut members = Vec::new();
            for member in list(value,"outbounds") {
                let tag = member.as_str().ok_or_else(|| problem("Некорректная группа sing-box."))?;
                needed.push(tag);
                members.push(name(tag));
            }
            output["outbounds"] = json!(members);
            if let Some(default) = value["default"].as_str() { output["default"] = json!(name(default)); }
        }
        // DNS is supplied by our tunnel. Provider listener and controller
        // settings are never merged into the application's local services.
        if output.get("domain_resolver").is_some() { output["domain_resolver"] = json!("atlas-resolver"); }
        result.push(output);
    }
    Ok(result)
}

fn rule_target(target: &str) -> Value {
    if matches!(target, "REJECT" | "REJECT-DROP") { json!({"action":"reject"}) }
    else { json!({"action":"route","outbound":target}) }
}

fn convert_rules(profile: &Profile, full_tunnel: bool, vpn: &str) -> Result<(Vec<Value>, String)> {
    let mut rules = Vec::new();
    let final_route = if full_tunnel { vpn } else { "DIRECT" }.to_owned();
    for entry in list(&profile.data, "rules") {
        let rule = entry.as_str().ok_or_else(|| problem("Некорректное правило маршрутизации."))?;
        if rule.trim_start().starts_with('#') { continue; }
        let parts = rule.split(',').map(str::trim).collect::<Vec<_>>();
        // The application switch owns the fallback route. Imported catch-all
        // rules are hidden in the editor and must neither override that choice
        // nor hide explicit rules appearing later in an existing profile.
        if matches!(parts.first(), Some(&"MATCH" | &"FINAL")) { continue; }
        if parts.len() < 3 { return Err(problem("Неполное правило маршрутизации.")); }
        let field = match parts[0] {
            "DOMAIN" => "domain", "DOMAIN-SUFFIX" => "domain_suffix", "DOMAIN-KEYWORD" => "domain_keyword",
            "PROCESS-NAME" => "process_name", "PROCESS-PATH" => "process_path",
            "IP-CIDR" | "IP-CIDR6" => "ip_cidr", "SRC-IP-CIDR" => "source_ip_cidr",
            _ => return Err(problem(format!("Тип правила \"{}\" ещё не перенесён.", parts[0]))),
        };
        if !full_tunnel || matches!(parts[2], "VPN" | "DIRECT" | "REJECT" | "REJECT-DROP") {
            let mut converted = rule_target(if parts[2] == "VPN" { vpn } else { parts[2] });
            converted[field] = json!([parts[1]]);
            rules.push(converted);
        }
    }
    Ok((rules, final_route))
}

fn ignored_proxy(node: &Value) -> bool {
    node.get("morphocyte-section").is_some() || is_section(node) || text(node, "type") == "reject"
}

fn group_outbounds(profile: &Profile, selected: &str) -> Result<Vec<Value>> {
    let ignored: BTreeSet<_> = list(&profile.data, "proxies").iter()
        .filter(|node| ignored_proxy(node)).map(|node| text(node, "name")).collect();
    list(&profile.data, "proxy-groups").iter().map(|group| {
        let mut members = list(group, "proxies").iter().filter(|member| {
            member.as_str().is_some_and(|name| !matches!(name, "REJECT" | "REJECT-DROP") && !ignored.contains(name))
        }).cloned().collect::<Vec<_>>();
        if members.is_empty() { members.push(json!("DIRECT")); }
        match text(group, "type") {
            "select" => {
                let choice = members.iter().find(|name| name.as_str() == Some(selected)).unwrap_or(&members[0]);
                Ok(json!({"tag":group["name"],"type":"selector","outbounds":members,"default":choice,
                    "interrupt_exist_connections":true}))
            }
            "url-test" => Ok(json!({"tag":group["name"],"type":"urltest","outbounds":members,
                "url":group["url"].as_str().unwrap_or("https://www.gstatic.com/generate_204"),
                "interval":format!("{}s",group["interval"].as_u64().unwrap_or(300).max(10))})),
            _ => Err(problem("Этот тип группы серверов ещё не перенесён.")),
        }
    }).collect()
}

fn retain_routed_groups<'a>(groups: &'a mut Vec<Value>, roots: impl Iterator<Item = &'a str>) -> BTreeSet<String> {
    let mut pending: Vec<_> = roots.collect();
    let mut required = BTreeSet::new();
    while let Some(tag) = pending.pop() {
        if !required.insert(tag.to_owned()) { continue; }
        let Some(group) = groups.iter().find(|group| text(group, "tag") == tag) else { continue; };
        if text(group, "type") == "selector" {
            pending.push(text(group, "default"));
        } else {
            pending.extend(list(group, "outbounds").iter().filter_map(Value::as_str));
        }
    }
    groups.retain(|group| required.contains(text(group, "tag")));
    for group in groups.iter_mut().filter(|group| text(group, "type") == "selector") {
        // Selecting a new server starts a new session, so the selected member is sufficient.
        group["outbounds"] = json!([group["default"]]);
    }
    required
}

impl Session {
    pub(crate) fn start(root: &Path, profile: &Profile, selected: &str, tunnel: bool, full_tunnel: bool) -> Result<Self> {
        Self::prepare(root,profile,selected,tunnel,full_tunnel,true,None,false)
    }

    pub(crate) fn start_probe(root: &Path, source: &Profile, nodes: &[&Value], uplink: Option<&str>) -> Result<Self> {
        let profile = Profile { data:json!({"proxies":nodes,"morphocyte-sing-box":source.data["morphocyte-sing-box"]}) };
        Self::prepare(root,&profile,"",false,false,true,uplink,true)
    }

    pub(crate) fn validate_tunnel(root: &Path, profile: &Profile) -> Result<()> {
        Self::prepare(root,profile,"",true,false,false,None,false)?;
        Ok(())
    }

    fn prepare(root: &Path, profile: &Profile, selected: &str, tunnel: bool, full_tunnel: bool, start: bool,
        probe_uplink: Option<&str>, probe_only: bool) -> Result<Self> {
        let mut groups = group_outbounds(profile, selected)?;
        let servers = profile.servers();
        let limit_to_routes = start && (tunnel || !selected.is_empty());
        let first = servers.first().map(|node| text(node, "name")).unwrap_or("DIRECT");
        let selected = if selected.is_empty() { first } else { selected };
        let vpn = if groups.iter().any(|group| text(group, "tag") == "VPN") { "VPN".to_owned() }
            else { groups.first().map(|group| text(group, "tag")).unwrap_or(selected).to_owned() };
        let (custom, final_route) = if tunnel { convert_rules(profile, full_tunnel, &vpn)? } else { (vec![], "DIRECT".into()) };
        let needed = limit_to_routes.then(|| retain_routed_groups(&mut groups,
            [selected, final_route.as_str()].into_iter().chain(custom.iter().filter_map(|rule| rule["outbound"].as_str()))));
        let included = |node: &Value| needed.as_ref().is_none_or(|tags| tags.contains(text(node, "name")));
        let uplink = if tunnel { super::physical_uplink() } else { probe_uplink.map(str::to_owned) };
        let secret = random_token()?;
        let probe_tag_prefix = format!("atlas-test-{}-", &random_token()?[..16]);
        let directory = root.join(".runtime-native").join(&secret[..24]);
        let mut ports = if start { LocalPorts::Live(Vec::new()) } else { LocalPorts::Validation(20_000) };
        let api = Controller::new(ports.reserve()?, secret);
        let speed = if tunnel { Some(Channel { port: ports.reserve()?, password: random_token()? }) } else { None };
        let users: BTreeMap<_, _> = servers.into_iter().filter(|node| included(node)).enumerate()
            .map(|(index, node)| (text(node,"name").to_owned(), format!("p{index}"))).collect();
        let probe = if users.is_empty() { None } else {
            Some(Arc::new(Probe { port: ports.reserve()?, password: random_token()?, users, bridges: BTreeMap::new() }))
        };
        fs::create_dir_all(&directory)?;
        let mut session = Self { engines: vec![], directory, controller: api, speed, probe, uplink };
        let mut outbounds = vec![json!({"tag":"DIRECT", "type":"direct"})];
        let mut xray_outbounds = Vec::new();
        let mut xray_inbounds = Vec::new();
        let mut xray_rules = Vec::new();
        let mut xray_configs = Vec::new();
        let mut probe_routes = BTreeMap::new();
        for node in list(&profile.data, "proxies") {
            if ignored_proxy(node) || !included(node) { continue; }
            let kind = text(node, "type");
            if kind == "sing-box" {
                let prefix = format!("{probe_tag_prefix}{}-", outbounds.len());
                outbounds.extend(sing_native(node, profile, &prefix)?);
            } else if matches!(kind, "xray" | "xray-profile") {
                let local = ports.reserve()?;
                let pass = random_token()?;
                if kind == "xray-profile" {
                    let mut full = xray_full(serde_json::from_str(text(node, "xray-json")).map_err(|_| problem("Некорректный JSON Xray."))?, local, &pass)?;
                    if add_xray_probe_route(&mut full, &pass) {
                        let tag = format!("{probe_tag_prefix}{}", probe_routes.len());
                        probe_routes.insert(text(node, "name").to_owned(), tag.clone());
                        outbounds.push(json!({"type":"socks","tag":tag,"server":"127.0.0.1",
                            "server_port":local,"version":"5","username":XRAY_PROBE_USER,"password":pass}));
                    }
                    xray_configs.push((Some(text(node, "name").to_owned()), full));
                } else {
                    let mut outbound: Value = if let Some(raw) = node["xray-outbound"].as_str() {
                        serde_json::from_str(raw).map_err(|_| problem("Некорректный выход Xray."))?
                    } else if node["xray-outbound"].is_object() {
                        node["xray-outbound"].clone()
                    } else {
                        xray_link(text(node, "xray-link"))?
                    };
                    xray_guard(&outbound)?;
                    let protocol = text(&outbound, "protocol").to_ascii_lowercase();
                    check_xray_protocol(&protocol)?;
                    outbound["protocol"] = json!(protocol);
                    let tag = format!("atlas-connection-{}", xray_outbounds.len() + 1);
                    if let Some(fragment) = outbound.as_object_mut().and_then(|object| object.remove("morphocyte-fragment")) {
                        let direct = format!("{tag}-fragment");
                        if outbound.get("streamSettings").is_none() { outbound["streamSettings"] = json!({}); }
                        if outbound["streamSettings"].get("sockopt").is_none() { outbound["streamSettings"]["sockopt"] = json!({}); }
                        outbound["streamSettings"]["sockopt"]["dialerProxy"] = json!(direct);
                        let mut settings = json!({"fragment":fragment});
                        if let Some(noises) = outbound.as_object_mut().expect("outbound").remove("morphocyte-noises") {
                            settings["noises"] = noises;
                        }
                        xray_outbounds.push(json!({"protocol":"freedom","tag":direct,"settings":settings}));
                    }
                    outbound["tag"] = json!(tag);
                    xray_rules.push(json!({"type":"field","inboundTag":[tag],"outboundTag":tag}));
                    xray_inbounds.push(xray_listener(local, &pass, &tag));
                    xray_outbounds.push(outbound);
                }
                outbounds.push(json!({"type":"socks","tag":node["name"],"server":"127.0.0.1",
                    "server_port":local,"version":"5","username":"morphocyte","password":pass}));
            } else {
                outbounds.push(sing_proxy(node)?);
            }
        }
        if !xray_outbounds.is_empty() {
            xray_configs.insert(0, (None, json!({"log":{"loglevel":"none"},"inbounds":xray_inbounds,"outbounds":xray_outbounds,
                "routing":{"domainStrategy":"AsIs","rules":xray_rules}})));
        }
        outbounds.extend(groups);
        let dns_port = (!xray_configs.is_empty()).then(|| ports.reserve()).transpose()?;
        let engines = root.join("ThirdPartySource").join("Engine");
        let singbox = engines.join("sing-box.exe");
        let xray = engines.join("xray.exe");
        let mut inbounds = Vec::new();
        let mut rules = Vec::new();
        if let Some(port) = dns_port {
            inbounds.push(json!({"type":"direct","tag":"atlas-bootstrap","listen":"127.0.0.1","listen_port":port}));
            rules.push(json!({"inbound":["atlas-bootstrap"],"action":"hijack-dns"}));
        }
        if let Some(channel) = &session.speed {
            inbounds.push(json!({"type":"http","tag":"atlas-speed","listen":"127.0.0.1","listen_port":channel.port,
                "users":[{"username":"morphocyte","password":channel.password}]}));
            rules.push(json!({"inbound":["atlas-speed"],"domain":speed::HOSTS,"port":[443],
                "action":"route","outbound":selected}));
            rules.push(json!({"inbound":["atlas-speed"],"action":"reject"}));
        }
        if let Some(probe) = &session.probe { probe.append_routes(&mut inbounds, &mut rules, &probe_routes); }
        if tunnel {
            inbounds.push(json!({"type":"tun","tag":"atlas-tun","interface_name":"MorphocyteTUN",
                "address":["172.19.0.1/30","fdfe:dcba:9876::1/126"],"auto_route":true,"strict_route":true,
                "dns_mode":"hijack","stack":"gvisor","mtu":1280}));
            // DNS and direct sockets opened by Xray can also be captured by TUN.
            if dns_port.is_some() || session.uplink.is_some() { rules.push(xray_egress_rule(&xray)); }
            rules.push(json!({"action":"sniff"}));
            rules.push(json!({"protocol":"dns","action":"hijack-dns"}));
        }
        let base_rule_count = rules.len();
        rules.extend(custom);
        let mut config = json!({"log":{"level":"warn"},"inbounds":inbounds,"outbounds":outbounds,
            "dns":{"servers":[{"type":"udp","tag":"atlas-resolver","server":"1.1.1.1"}],"final":"atlas-resolver"},
            "route":{"rules":rules,"final":final_route,"auto_detect_interface":tunnel,"default_domain_resolver":"atlas-resolver"},
            "experimental":{"clash_api":{"external_controller":format!("127.0.0.1:{}",session.controller.port),"secret":session.controller.secret}}});
        if let Some(interface) = session.uplink.as_deref().filter(|_| !tunnel || dns_port.is_some()) {
            config["route"]["auto_detect_interface"] = json!(false);
            config["route"]["default_interface"] = json!(interface);
            if dns_port.is_some() {
                let local = super::loopback().ok_or_else(|| problem("Не найден петлевой интерфейс для Xray."))?;
                for proxy in config["outbounds"].as_array_mut().expect("generated array") {
                    if text(proxy, "type") == "socks" && text(proxy, "server") == "127.0.0.1" {
                        proxy["bind_interface"] = json!(local);
                    }
                }
            }
        }
        let main = session.write_config("sing-box.json", &config)?;
        let mut bridge_paths = Vec::new();
        let mut waiting_bridges = Vec::new();
        if let Some(dns_port) = dns_port {
            for (index, (name, config)) in xray_configs.iter_mut().enumerate() {
                configure_xray_dns(config, dns_port, session.uplink.as_deref())?;
                let path = session.write_config(&format!("xray-{index}.json"), config)?;
                if probe_only && let Some(name) = name {
                    let port = config["inbounds"][0]["port"].as_u64().and_then(|port| u16::try_from(port).ok())
                        .ok_or_else(|| problem("Некорректный локальный порт проверки."))?;
                    Arc::get_mut(session.probe.as_mut().expect("probe users")).expect("unshared probe")
                        .bridges.insert(name.clone(), ProbeBridge { executable: xray.clone(), config: path,
                            address: SocketAddr::from(([127, 0, 0, 1], port)) });
                    continue;
                }
                bridge_paths.push(path);
                if let Some(port) = config["inbounds"][0]["port"].as_u64().and_then(|port| u16::try_from(port).ok()) {
                    waiting_bridges.push(SocketAddr::from(([127, 0, 0, 1], port)));
                }
            }
        }
        if !start {
            validate(&singbox, &["check","-c"], &main)?;
            for path in &bridge_paths { validate(&xray, &["run","-test","-config"], path)?; }

            // Both TUN modes use the same Xray configs. Only sing-box routing changes.
            let (custom, final_route) = convert_rules(profile, true, &vpn)?;
            let rules = config["route"]["rules"].as_array_mut().expect("generated route rules");
            rules.truncate(base_rule_count);
            rules.extend(custom);
            config["route"]["final"] = json!(final_route);
            let main = session.write_config("sing-box.json", &config)?;
            validate(&singbox, &["check","-c"], &main)?;
            return Ok(session);
        }
        drop(ports);
        for path in &bridge_paths { session.engines.push(spawn(&xray, &["run","-config"], path)?); }
        session.engines.push(spawn(&singbox, &["run","-c"], &main)?);
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut controller_ready = false;
        loop {
            let ready = session.api("version");
            for engine in &mut session.engines {
                if let Some(status) = engine.child.try_wait()? {
                    return Err(problem(format!("{} завершился при запуске VPN ({}).",
                        engine.name, status.code().unwrap_or_default())));
                }
            }
            match ready {
                Ok(_) => {
                    controller_ready = true;
                    waiting_bridges.retain(|address| TcpStream::connect_timeout(address, Duration::from_millis(20)).is_err());
                    if waiting_bridges.is_empty() { return Ok(session); }
                }
                Err(error) if socket_exhausted(error.as_ref()) => return Err(error),
                Err(_) => {}
            }
            if Instant::now() >= deadline {
                return Err(problem(if !controller_ready {
                    "Ядро не открыло локальный канал управления."
                } else {
                    "Xray не открыл локальный порт для подключения."
                }));
            }
            thread::sleep(Duration::from_millis(40));
        }
    }

    fn write_config(&self, name: &str, config: &Value) -> Result<PathBuf> {
        let path = self.directory.join(name);
        fs::write(&path, serde_json::to_vec(config)?)?;
        Ok(path)
    }

    pub(crate) fn running(&mut self) -> bool {
        !self.engines.is_empty() && self.engines.iter_mut().all(|engine| matches!(engine.child.try_wait(), Ok(None)))
    }

    pub(crate) fn api(&self, path: &str) -> Result<Value> {
        self.controller.api(path)
    }

    pub(crate) fn latency(&self, tag: &str) -> Result<i64> {
        self.prober()?.latency(tag, None)
    }

    pub(crate) fn prober(&self) -> Result<Arc<Probe>> {
        self.probe.clone().ok_or_else(|| problem("В ядре нет серверов для проверки."))
    }

    pub(crate) fn controller(&self) -> Controller {
        self.controller.clone()
    }

    pub(crate) fn uplink(&self) -> Option<&str> { self.uplink.as_deref() }

    pub(super) fn speed_channel(&self) -> Option<&Channel> { self.speed.as_ref() }
}

impl Controller {
    fn new(port: u16, secret: String) -> Self {
        Self { port, secret, agent: http_agent(Duration::from_secs(5)) }
    }

    fn request(&self, path: &str) -> ureq::RequestBuilder<ureq::typestate::WithoutBody> {
        self.agent.get(format!("http://127.0.0.1:{}/{path}", self.port))
            .header("Authorization", format!("Bearer {}", self.secret))
    }

    pub(crate) fn api(&self, path: &str) -> Result<Value> {
        let mut response = self.request(path).call()?;
        Ok(response.body_mut().read_json()?)
    }

    pub(crate) fn stream_traffic(&self, stopped: &AtomicBool, mut sample: impl FnMut(u64, u64)) -> Result<()> {
        let mut response = self.request("traffic").config()
            .timeout_global(None)
            .timeout_connect(Some(Duration::from_secs(4)))
            .timeout_recv_response(Some(Duration::from_secs(4)))
            .timeout_per_read(Some(Duration::from_secs(4)))
            .timeout_per_write(Some(Duration::from_secs(4)))
            .build().call()?;
        let mut reader = BufReader::new(response.body_mut().with_config().limit(u64::MAX).reader());
        let mut line = Vec::with_capacity(256);
        while !stopped.load(Ordering::Acquire) {
            line.clear();
            if reader.by_ref().take(1024).read_until(b'\n', &mut line)? == 0 { break; }
            if !line.ends_with(b"\n") {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "Некорректный ответ счётчиков трафика.").into());
            }
            let data: Value = serde_json::from_slice(&line)?;
            if let (Some(receive), Some(send)) = (data["down"].as_u64(), data["up"].as_u64()) {
                sample(receive, send);
            }
        }
        Ok(())
    }

}

fn validate(executable: &Path, arguments: &[&str], config: &Path) -> Result<()> {
    let diagnostics = cfg!(test) && std::env::var_os("ATLAS_CORE_DIAGNOSTICS").is_some();
    let status = Command::new(executable).args(arguments).arg(config).creation_flags(NO_WINDOW)
        .stdin(Stdio::null()).stdout(if diagnostics { Stdio::inherit() } else { Stdio::null() })
        .stderr(if diagnostics { Stdio::inherit() } else { Stdio::null() }).status()?;
    if !status.success() {
        return Err(problem(format!("{} отклонил сгенерированный профиль.", executable.file_name().unwrap_or_default().to_string_lossy())));
    }
    Ok(())
}

fn spawn(executable: &Path, arguments: &[&str], config: &Path) -> Result<Engine> {
    let mut child = Command::new(executable).args(arguments).arg(config).creation_flags(NO_WINDOW)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
    match crate::desktop::attach_backend(&child) {
        Ok(job) => Ok(Engine { _job: job, child, name: executable.file_name().unwrap_or_default().to_string_lossy().into_owned() }),
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(error.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, net::TcpStream};

    #[test]
    fn subscription_keeps_loopback_and_balancer_routing_without_provider_listeners() {
        let rules = json!([
            {"type":"field","inboundTag":["socks","http-in","tun-in"],"balancerTag":"first"},
            {"type":"field","inboundTag":["fallback-in"],"balancerTag":"second"}
        ]);
        let balancers = json!([
            {"tag":"first","selector":["primary"],"fallbackTag":"retry"},
            {"tag":"second","selector":["backup"]}
        ]);
        let source = json!({
            "inbounds":[{"protocol":"socks","tag":"socks","port":10808,"sniffing":{"enabled":true}},
                {"protocol":"dokodemo-door","tag":"fallback-in","port":10801}],
            "outbounds":[{"protocol":"Trojan","tag":"primary"},{"protocol":"vmess","tag":"backup"},
                {"protocol":"loopback","tag":"retry","settings":{"inboundTag":"fallback-in"}},
                {"protocol":"dns","tag":"dns-out"},{"protocol":"block","tag":"block"}],
            "routing":{"rules":rules,"balancers":balancers},
            "dns":{"servers":["https://example.test/dns-query"],"queryStrategy":"UseIPv4"},
            "observatory":{"subjectSelector":["primary","backup"],"probeURL":"https://www.gstatic.com/generate_204","probeInterval":"10s"}
        });
        let original = source.clone();
        let mut config = xray_full(source, 22000, "local-secret").unwrap();
        assert_eq!(list(&config,"inbounds").len(), 1);
        assert_eq!(config["inbounds"][0]["listen"], "127.0.0.1");
        assert_eq!(config["inbounds"][0]["port"], 22000);
        assert_eq!(config["inbounds"][0]["tag"], "socks");
        assert_eq!(config["routing"]["rules"], rules);
        assert_eq!(config["routing"]["balancers"], balancers);
        assert_eq!(config["dns"],original["dns"]);
        assert_eq!(config["observatory"],original["observatory"]);
        let mut outbounds=original["outbounds"].clone();
        outbounds[0]["protocol"]=json!("trojan");
        assert_eq!(config["outbounds"],outbounds);
        assert_eq!(config["outbounds"][2]["settings"]["inboundTag"], "fallback-in");
        assert!(!add_xray_probe_route(&mut config, "local-secret"));
    }

    #[test]
    fn happ_fragment_and_noises_parameters_are_kept_for_xray() {
        let link="vless://00000000-0000-4000-8000-000000000001@example.test:443?security=tls&fragment=1-10,5-20,tlshello&noises=rand,50-150,10-50,ipv4#test";
        let profile=Profile::parse(link).unwrap();
        assert_eq!(text(profile.servers()[0],"type"),"xray");
        let outbound=xray_link(link).unwrap();
        assert_eq!(outbound["morphocyte-fragment"],json!({"length":"1-10","interval":"5-20","packets":"tlshello"}));
        assert_eq!(outbound["morphocyte-noises"],json!([{"type":"rand","packet":"50-150","delay":"10-50","applyTo":"ipv4"}]));
        assert!(xray_link("vless://id@example.test:443?noises=rand,50-150,10-50").is_err());
    }

    // Run explicitly with a local subscription on stdin and a clean backend with bundled cores.
    #[test]
    #[ignore]
    fn validate_subscription_with_bundled_cores() {
        let root = PathBuf::from(std::env::var_os("ATLAS_CHECK_BACKEND").expect("isolated backend"));
        let mut input = String::new();
        io::stdin().take(super::super::profile::MAX_PROFILE as u64 + 1).read_to_string(&mut input).unwrap();
        let profile = Profile::parse(&input).unwrap();
        let count = profile.servers().len();
        assert!(count > 0);
        Session::validate_tunnel(&root, &profile).unwrap();
        println!("Validated {count} subscription profiles");
    }

    #[test]
    #[ignore]
    fn compare_https_probe_with_direct_xray_socks() {
        use std::io::Read;
        let root=PathBuf::from(std::env::var_os("ATLAS_CHECK_BACKEND").expect("isolated backend"));
        let mut input=String::new();
        io::stdin().take(super::super::profile::MAX_PROFILE as u64+1).read_to_string(&mut input).unwrap();
        let profile=Profile::parse(&input).unwrap();
        let filter=std::env::var("ATLAS_LIVE_FILTER").unwrap_or_default();
        let uplink=super::super::physical_uplink();
        assert!(uplink.is_some(),"physical interface must be known");
        for (index,node) in profile.servers().into_iter().enumerate() {
            if !filter.is_empty() && !filter.split(',').any(|value|value.parse::<usize>().ok()==Some(index)) { continue; }
            let name=text(node,"name");
            let session=Session::start_probe(&root,&profile,&[node],uplink.as_deref()).unwrap();
            let probe=session.prober().unwrap();
            let normal=probe.latency(name,None);
            let bridge=&probe.bridges[name];
            let _core=bridge.start(None).unwrap();
            let config:Value=serde_json::from_slice(&fs::read(&bridge.config).unwrap()).unwrap();
            let password=config["inbounds"][0]["settings"]["accounts"][0]["pass"].as_str().unwrap();
            let deadline=Instant::now()+Duration::from_secs(8);
            let mut replies=Vec::new();
            for (host,path) in PROBE_SITES {
                let remaining=deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() { break; }
                let output=Command::new(r"C:\Windows\System32\curl.exe").args(["--silent","--output","NUL",
                    "--connect-timeout","3","--max-time",&remaining.as_secs_f64().min(4.0).to_string(),
                    "--proxy",&format!("socks5h://{}",bridge.address),"--proxy-user",&format!("morphocyte:{password}"),
                    "--header","Cache-Control: no-cache","--write-out","%{http_code} %{time_total}",
                    &format!("https://{host}{path}")]).creation_flags(NO_WINDOW).output().unwrap();
                let response=String::from_utf8_lossy(&output.stdout).to_string();
                let success=output.status.success() && response.starts_with('2');
                replies.push(format!("{} {response}",output.status.code().unwrap_or(-1)));
                if success { break; }
            }
            println!("Index {index}: app {:?}; direct SOCKS {:?}",normal.as_ref().map_err(|_|"no response"),replies);
        }
    }

    #[test]
    #[ignore]
    fn measure_live_subscription() {
        let root = PathBuf::from(std::env::var_os("ATLAS_CHECK_BACKEND").expect("isolated backend"));
        let mut input = String::new();
        io::stdin().take(super::super::profile::MAX_PROFILE as u64 + 1).read_to_string(&mut input).unwrap();
        let profile = Profile::parse(&input).unwrap();
        let uplink = super::super::physical_uplink();
        let total = Instant::now();
        let filter = std::env::var("ATLAS_LIVE_FILTER").unwrap_or_default();
        let direct = std::env::var("ATLAS_LIVE_METHOD").ok().as_deref() == Some("tcp");
        for (index,node) in profile.servers().into_iter().enumerate() {
            if !filter.is_empty() && !filter.split(',').any(|value| value.parse::<usize>() == Ok(index)) { continue; }
            if direct {
                if let Some(endpoint) = super::super::endpoint_probe::Endpoint::from_node(node) {
                    let interface = uplink.as_deref().and_then(|name| super::super::adapters().into_iter().find(|row| row.name==name).map(|row| row.index));
                    println!("{} | TCP {:?}",text(node,"name"),endpoint.measure(super::super::endpoint_probe::Method::Tcp,interface,
                        &AtomicBool::new(false)).map_err(|error| error.to_string()));
                }
                continue;
            }
            let started = Instant::now();
            let session = Session::start_probe(&root,&profile,&[node],uplink.as_deref());
            let setup = started.elapsed().as_millis();
            let result = session.and_then(|session| session.prober()?.latency(text(node,"name"),None));
            println!("{} | setup {} ms | {:?} | total {} ms",text(node,"name"),setup,
                result.as_ref().map_err(|error| error.to_string()),started.elapsed().as_millis());
        }
        println!("Batch total {} ms",total.elapsed().as_millis());
    }

    #[test]
    fn routing_mode_owns_the_fallback_including_old_subscription_profiles() {
        for fallback in [None, Some("MATCH,VPN"), Some("FINAL,VPN"), Some("MATCH,DIRECT"),
            Some("MATCH,REJECT"), Some("FINAL,provider-group")] {
            let mut entries = Vec::new();
            if let Some(rule) = fallback { entries.push(json!(rule)); }
            let empty = Profile { data: json!({"rules":entries}) };
            assert_eq!(convert_rules(&empty, false, "selected").unwrap(), (vec![], "DIRECT".to_owned()));
            entries.extend([
                json!("DOMAIN,only-vpn.invalid,VPN"), json!("PROCESS-NAME,Direct.exe,DIRECT"),
                json!("IP-CIDR,192.0.2.0/24,REJECT"), json!("# disabled: DOMAIN,disabled.invalid,VPN"),
            ]);
            let profile = Profile { data: json!({"rules":entries}) };
            let expected = vec![
                json!({"action":"route","outbound":"selected","domain":["only-vpn.invalid"]}),
                json!({"action":"route","outbound":"DIRECT","process_name":["Direct.exe"]}),
                json!({"action":"reject","ip_cidr":["192.0.2.0/24"]}),
            ];
            assert_eq!(convert_rules(&profile, false, "selected").unwrap(), (expected.clone(), "DIRECT".to_owned()));
            assert_eq!(convert_rules(&profile, true, "selected").unwrap(), (expected, "selected".to_owned()));
        }
        let imported = Profile::parse("vless://00000000-0000-4000-8000-000000000001@127.0.0.1:443#test").unwrap();
        assert!(list(&imported.data,"rules").is_empty(), "new subscriptions must not add hidden catch-all rules");
    }

    #[test]
    #[ignore]
    fn bundled_core_routes_only_explicit_targets_when_full_traffic_is_off() {
        use std::io::Write;
        fn responder(body: &'static str) -> (u16, Arc<AtomicBool>, thread::JoinHandle<()>) {
            let listener = bind_port().unwrap();
            let port = port(&listener).unwrap();
            listener.set_nonblocking(true).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = stop.clone();
            let task = thread::spawn(move || {
                while !stopped.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                            let mut reader = BufReader::new(&mut stream);
                            let mut line = String::new();
                            while reader.read_line(&mut line).unwrap_or(0)>0 {
                                if line.ends_with("\r\n\r\n") { break; }
                                if line.len()>8192 { break; }
                            }
                            drop(reader);
                            if line.starts_with("CONNECT ") {
                                stream.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").unwrap();
                                let mut reader = BufReader::new(&mut stream);
                                line.clear();
                                while reader.read_line(&mut line).unwrap_or(0)>0 {
                                    if line.ends_with("\r\n\r\n") || line.len()>8192 { break; }
                                }
                            }
                            let _ = write!(stream,"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
                        }
                        Err(error) if error.kind()==io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
                        Err(error) => panic!("{error}"),
                    }
                }
            });
            (port,stop,task)
        }
        let root = PathBuf::from(std::env::var_os("ATLAS_CHECK_BACKEND").expect("isolated backend"));
        let (direct_port, direct_stop, direct_task) = responder("direct");
        let (vpn_port, vpn_stop, vpn_task) = responder("vpn");
        let directory = root.join(format!("routing-test-{}",random_token().unwrap()));
        fs::create_dir(&directory).unwrap();
        for full in [false,true] {
            // Existing profiles keep MATCH before explicit rules. It must not
            // override the switch or prevent the later explicit rule working.
            let mut rules = vec![json!("MATCH,VPN"),json!("DOMAIN,routed.invalid,VPN")];
            if full { rules.push(json!("IP-CIDR,127.0.0.1/32,DIRECT")); }
            let (rules,final_route)=convert_rules(&Profile{data:json!({"rules":rules})},full,"VPN").unwrap();
            let listener=bind_port().unwrap();
            let proxy_port=port(&listener).unwrap();
            let config=json!({"log":{"level":"error"},
                "inbounds":[{"type":"http","tag":"test-in","listen":"127.0.0.1","listen_port":proxy_port}],
                "outbounds":[{"type":"direct","tag":"DIRECT"},{"type":"http","tag":"VPN","server":"127.0.0.1","server_port":vpn_port}],
                "route":{"rules":rules,"final":final_route}});
            let file=directory.join(format!("{full}.json"));
            fs::write(&file,serde_json::to_vec(&config).unwrap()).unwrap();
            let executable=root.join("ThirdPartySource/Engine/sing-box.exe");
            validate(&executable,&["check","-c"],&file).unwrap();
            drop(listener);
            let _core=spawn(&executable,&["run","-c"],&file).unwrap();
            let address=SocketAddr::from(([127,0,0,1],proxy_port));
            let deadline=Instant::now()+Duration::from_secs(5);
            while TcpStream::connect_timeout(&address,Duration::from_millis(20)).is_err() {
                assert!(Instant::now()<deadline,"test core did not start");
                thread::sleep(Duration::from_millis(20));
            }
            let agent=ureq::Agent::new_with_config(ureq::config::Config::builder()
                .proxy(Some(ureq::Proxy::new(&format!("http://127.0.0.1:{proxy_port}")).unwrap()))
                .timeout_global(Some(Duration::from_secs(3))).max_idle_connections(0).build());
            let fetch=|host:&str| agent.get(format!("http://{host}:{direct_port}/test")).call().unwrap()
                .body_mut().read_to_string().unwrap();
            assert_eq!(fetch("127.0.0.1"),"direct","ordinary/direct-exception traffic unexpectedly reached VPN");
            assert_eq!(fetch("routed.invalid"),"vpn","explicit VPN rule was ignored");
            if full { assert_eq!(fetch("127.0.0.2"),"vpn","full traffic mode did not send unmatched traffic to VPN"); }
        }
        direct_stop.store(true,Ordering::Release);
        vpn_stop.store(true,Ordering::Release);
        direct_task.join().unwrap();
        vpn_task.join().unwrap();
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn full_tunnel_keeps_explicit_vpn_rule_before_direct_process_rule() {
        let profile = Profile { data: json!({"rules":[
            "DOMAIN,example.test,VPN", "PROCESS-NAME,Example.exe,DIRECT", "MATCH,DIRECT"
        ]}) };
        let (rules, final_route) = convert_rules(&profile, true, "selected").unwrap();
        assert_eq!(rules, vec![
            json!({"action":"route","outbound":"selected","domain":["example.test"]}),
            json!({"action":"route","outbound":"DIRECT","process_name":["Example.exe"]}),
        ]);
        assert_eq!(final_route, "selected");
    }

    #[test]
    fn routes_keep_the_selected_server_explicit_targets_and_active_auto_groups() {
        let profile = Profile { data:json!({"proxy-groups":[
            {"name":"VPN","type":"select","proxies":["unused","selected"]},
            {"name":"active","type":"select","proxies":["test-pool","unused"]},
            {"name":"test-pool","type":"url-test","proxies":["first","second"]},
            {"name":"unused-pool","type":"url-test","proxies":["elsewhere"]}
        ]}) };
        let mut groups = group_outbounds(&profile, "selected").unwrap();
        let required = retain_routed_groups(&mut groups, ["VPN","active","explicit"].into_iter());
        let expected = ["VPN","active","test-pool","selected","first","second","explicit"]
            .into_iter().map(str::to_owned).collect();
        assert_eq!(required, expected);
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0]["outbounds"], json!(["selected"]));
        assert_eq!(groups[1]["outbounds"], json!(["test-pool"]));
        assert_eq!(groups[2]["outbounds"], json!(["first","second"]));
    }

    #[test]
    fn xray_egress_is_limited_to_the_bundled_path_in_tun() {
        let rule = xray_egress_rule(Path::new(r"Z:\Морфоцит (тест)\Engine\xray.exe"));
        assert_eq!(rule, json!({
            "inbound":["atlas-tun"],
            "process_path_regex":[r"(?i)^Z:\\Морфоцит \(тест\)\\Engine\\xray\.exe$"],
            "action":"route",
            "outbound":"DIRECT"
        }));
    }

    #[test]
    fn xray_uses_physical_interface_for_direct_and_proxy_dials() {
        let mut config = json!({"outbounds":[
            {"protocol":"hysteria"},
            {"protocol":"freedom","streamSettings":{"sockopt":{"tcpFastOpen":true}}},
            {"protocol":"blackhole"}
        ]});
        configure_xray_dns(&mut config, 20100, Some("Ethernet")).unwrap();
        assert_eq!(config["outbounds"][0]["streamSettings"]["sockopt"]["interface"], "Ethernet");
        let direct = &config["outbounds"][1]["streamSettings"]["sockopt"];
        assert_eq!(direct["interface"], "Ethernet");
        assert_eq!(direct["tcpFastOpen"], true);
        assert!(direct.get("domainStrategy").is_none());
        assert!(config["outbounds"][2].get("streamSettings").is_none());
    }

    fn read_request(stream: &mut BufReader<TcpStream>, path: &str) {
        let mut line = String::new();
        stream.read_line(&mut line).unwrap();
        assert!(line.starts_with(&format!("GET /{path} ")), "{line}");
        loop {
            line.clear();
            assert!(stream.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" { break; }
        }
    }

    #[test]
    fn traffic_stays_on_one_connection_beyond_the_normal_api_deadline() {
        let listener = bind_port().unwrap();
        let controller = Controller::new(port(&listener).unwrap(), "test-token".to_owned());
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut stream = BufReader::new(stream);
            read_request(&mut stream, "traffic");
            let stream = stream.get_mut();
            stream.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
            for i in 0..10 {
                let chunk = format!("{{\"down\":{i},\"up\":{i}}}\n");
                write!(stream, "{:x}\r\n{chunk}\r\n", chunk.len()).unwrap();
                if i < 9 { thread::sleep(Duration::from_millis(625)); }
            }
        });
        let stopped = AtomicBool::new(false);
        let mut readings = Vec::new();
        let outcome = controller.stream_traffic(&stopped, |down, up| {
            assert_eq!(down, up);
            readings.push(down);
            if readings.len() == 10 { stopped.store(true, Ordering::Release); }
        });
        outcome.unwrap();
        assert_eq!(readings, (0..10).collect::<Vec<_>>());
        server.join().unwrap();
    }

    #[test]
    fn controller_clones_reuse_the_local_connection() {
        let listener = bind_port().unwrap();
        let controller = Controller::new(port(&listener).unwrap(), "test-token".to_owned());
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut stream = BufReader::new(stream);
            for path in ["version", "connections"] {
                read_request(&mut stream, path);
                stream.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}").unwrap();
            }
        });
        assert_eq!(controller.api("version").unwrap(), json!({}));
        assert_eq!(controller.clone().api("connections").unwrap(), json!({}));
        server.join().unwrap();
    }

    #[test]
    fn cancelled_ping_skips_remaining_checks() {
        let probe = Probe { port: 1, password: "test-token".to_owned(), bridges: BTreeMap::new(),
            users: BTreeMap::from([("server".to_owned(), "p0".to_owned())]) };
        let stopped = AtomicBool::new(true);
        let error = probe.latency("server", Some(&stopped)).unwrap_err();
        assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    #[ignore]
    fn probe_bridges_start_on_demand_and_exit_after_use() {
        use windows::Win32::System::Threading::{OpenProcess, GetExitCodeProcess, PROCESS_QUERY_LIMITED_INFORMATION};
        use windows::Win32::Foundation::CloseHandle;
        let root = PathBuf::from(std::env::var_os("ATLAS_CHECK_BACKEND").expect("isolated backend"));
        let nodes = (0..54).map(|index| json!({"type":"xray-profile","name":format!("probe-{index}"),
            "xray-json":json!({"outbounds":[{"protocol":"freedom","tag":"direct"}]}).to_string()})).collect::<Vec<_>>();
        let profile = Profile { data: json!({"proxies":nodes}) };
        let nodes = profile.servers();
        let session = Session::start_probe(&root, &profile, &nodes, None).unwrap();
        assert_eq!(session.engines.len(), 1, "54 idle profiles must not spawn 54 cores");
        let probe = session.prober().unwrap();
        let bridge = &probe.bridges["probe-0"];
        let engine = bridge.start(None).unwrap();
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, engine.child.id()) }.unwrap();
        drop(engine);
        let mut code = 259;
        assert!(unsafe { GetExitCodeProcess(handle, &mut code) }.is_ok());
        unsafe { CloseHandle(handle) }.unwrap();
        assert_ne!(code, 259, "temporary Xray remained running after measurement");
        assert!(TcpStream::connect_timeout(&bridge.address, Duration::from_millis(100)).is_err());
        fs::write(&probe.bridges["probe-2"].config, b"{").unwrap();
        assert!(probe.latency("probe-2", None).is_err(), "a broken core config must be reported");
        let next = probe.bridges["probe-3"].start(None).unwrap();
        drop(next);
        let cancelled = AtomicBool::new(true);
        let error = probe.latency("probe-1", Some(&cancelled)).unwrap_err();
        assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::Interrupted);
        assert!(session.api("version").is_ok(), "a finished probe must keep the coordinator usable");
        let directory = session.directory.clone();
        drop(probe);
        drop(session);
        assert!(!directory.exists(), "temporary core configs were not cleaned up");
    }

    #[test]
    fn identifies_port_exhaustion_inside_the_http_error() {
        let error = io::Error::other(ureq::Error::Io(io::Error::from_raw_os_error(10055)));
        assert!(socket_exhausted(&error));
        assert!(!socket_exhausted(&io::Error::from_raw_os_error(10061)));
    }
}
