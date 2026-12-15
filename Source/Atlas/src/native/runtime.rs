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
    _job: Option<OwnedHandle>,
    errors: super::diagnostics::Errors,
    readers: Vec<thread::JoinHandle<()>>,
    child: Child,
    name: String,
}

impl Drop for Engine {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) { let _ = self.child.kill(); }
        let _ = self.child.wait();
        drop(self._job.take());
        for reader in self.readers.drain(..) { let _ = reader.join(); }
    }
}

#[derive(Debug)]
struct CoreFailure {message:String,resource:Option<io::Error>}
impl std::fmt::Display for CoreFailure {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{f.write_str(&self.message)}
}
impl std::error::Error for CoreFailure {
    fn source(&self)->Option<&(dyn std::error::Error+'static)>{self.resource.as_ref().map(|error|error as &dyn std::error::Error)}
}

impl Engine {
    fn failure(&mut self,status:std::process::ExitStatus)->Box<dyn std::error::Error+Send+Sync> {
        drop(self._job.take());
        for reader in self.readers.drain(..){let _=reader.join();}
        let errors=self.errors.lock().unwrap_or_else(|e|e.into_inner());
        Box::new(CoreFailure {
            message:format!("{} завершился ({}). {}",self.name,status.code().unwrap_or(-1),errors.back().map(String::as_str).unwrap_or("Причина не указана ядром.")),
            resource:errors.iter().any(|message|message.contains("(10055)")).then(||io::Error::from_raw_os_error(10055)),
        })
    }
}

pub(crate) struct Session {
    engines: Vec<Engine>,
    directory: PathBuf,
    lease: Option<fs::File>,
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
                return Err(engine.failure(status));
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
        super::session_files::remove(&self.directory, self.lease.take());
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
    let userinfo = decoded_text(url.username()) + &url.password().map(|pass| format!(":{}", decoded_text(pass))).unwrap_or_default();
    let mut options = std::collections::HashMap::new();
    for (key, value) in url.query_pairs() {
        if options.insert(key.to_ascii_lowercase(), value).is_some() { return Err(invalid()); }
    }
    let get = |key: &str| options.get(key).map_or("", AsRef::as_ref);
    let default = |key: &str, fallback| options.get(key).map_or(fallback, AsRef::as_ref);
    let identity = if hysteria && !get("auth").is_empty() { get("auth") } else { &userinfo };
    if identity.is_empty() || identity.chars().any(char::is_control) { return Err(invalid()); }
    let network = if hysteria { "hysteria" } else { default("type","tcp") };
    if !matches!(network,"tcp"|"raw"|"ws"|"grpc"|"httpupgrade"|"xhttp"|"splithttp"|"hysteria") { return Err(invalid()); }
    let security = if hysteria { "tls" } else { default("security",if trojan { "tls" } else { "none" }) };
    if !matches!(security,"none"|"tls"|"reality") {
        return Err(invalid());
    }
    let mut stream = json!({"network":network, "security":security});
    let (protocol, settings) = if hysteria {
        stream["hysteriaSettings"] = json!({"version":2,"auth":identity});
        ("hysteria",json!({"version":2,"address":host,"port":port}))
    } else if trojan {
        ("trojan",json!({"servers":[{"address":host,"port":port,"password":identity}]}))
    } else {
        ("vless",json!({"vnext":[{"address":host,"port":port,"users":[{"id":identity,"encryption":default("encryption","none"),"flow":get("flow")}]}]}))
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
    if hysteria {
        let ports=if !get("mport").is_empty() {get("mport")} else {get("port")};
        if !ports.is_empty() {
            let interval=get("mporthopint").trim_end_matches('s');
            let interval=if interval.is_empty() {30} else {interval.parse::<u32>().map_err(|_|invalid())?};
            if interval<5 {return Err(problem("Интервал смены портов Hysteria должен быть не меньше 5 секунд."));}
            if stream.get("finalmask").is_none() {stream["finalmask"]=json!({});}
            if stream["finalmask"].get("udp").is_none() {stream["finalmask"]["udp"]=json!([]);}
            let masks=stream["finalmask"]["udp"].as_array_mut().ok_or_else(invalid)?;
            if masks.iter().any(|m|text(m,"type").eq_ignore_ascii_case("udphop")) {return Err(problem("Смена портов Hysteria задана дважды."));}
            masks.push(json!({"type":"udphop","settings":{"mode":"intervalRemote","remotePorts":ports,"interval":interval}}));
        }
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
        "grpc" => stream["grpcSettings"] = json!({"serviceName":get("servicename"),"multiMode":get("mode")=="multi","authority":get("authority")}),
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

// Titles are arbitrary provider text. Only report protocols actually present
// in the outbound, and never display arbitrary strings from the settings.
pub(super) fn xray_label(node: &Value) -> String {
    fn label(outbound: &Value, json: bool) -> String {
        let protocol = text(outbound, "protocol").to_ascii_lowercase();
        let stream = &outbound["streamSettings"];
        let mut parts = Vec::new();
        if matches!(protocol.as_str(), "hysteria" | "hysteria2") {
            let v2 = protocol == "hysteria2" || outbound["settings"]["version"] == 2
                || stream["hysteriaSettings"]["version"] == 2;
            parts.extend([if v2 {"HYSTERIA2"} else {"HYSTERIA"}, "QUIC"]);
        } else if xray_peer(&protocol) {
            parts.push(protocol.as_str());
            let network = text(stream, "network");
            match network {
                "" | "raw" if !matches!(protocol.as_str(), "wireguard" | "masque") => parts.push("TCP"),
                "tcp" | "ws" | "grpc" | "xhttp" | "httpupgrade" | "kcp" | "quic" => parts.push(network),
                "splithttp" => parts.push("XHTTP"),
                _ => {}
            }
        } else { parts.push("XRAY"); }
        let security = text(stream, "security");
        if matches!(security, "tls" | "reality") { parts.push(security); }
        if json { parts.push("JSON"); }
        parts.join(" / ").to_ascii_uppercase()
    }
    if let Some(link) = node["xray-link"].as_str() {
        return xray_link(link).map(|o| label(&o,false)).unwrap_or_else(|_| "XRAY".into());
    }
    if let Some(value) = node.get("xray-outbound") {
        return match value.as_str() {
            Some(raw) => serde_json::from_str(raw).map(|v| label(&v,true)).unwrap_or_else(|_|"XRAY / JSON".into()),
            None => label(value,true),
        };
    }
    let Ok(config) = serde_json::from_str::<Value>(text(node,"xray-json")) else { return "XRAY / JSON".into() };
    if !list(&config["routing"],"balancers").is_empty() { return "XRAY / АВТО / JSON".into(); }
    let mut peers = list(&config,"outbounds").iter().filter(|o| !matches!(text(o,"protocol").to_ascii_lowercase().as_str(),
        "direct" | "freedom" | "block" | "blackhole" | "loopback" | "dns"));
    match (peers.next(), peers.next()) {
        (Some(peer), None) => label(peer,true),
        _ => "XRAY / JSON".into(),
    }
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
    value["log"] = json!({"loglevel":"error"});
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
        let hysteria = matches!(text(node,"protocol"),"hysteria"|"hysteria2");
        let direct = matches!(text(node, "protocol"), "freedom" | "direct") && uplink.is_some();
        if !proxy && !direct { continue; }
        if node.get("streamSettings").is_none() { node["streamSettings"] = json!({}); }
        let stream = node["streamSettings"].as_object_mut().ok_or_else(|| problem("Некорректный транспорт Xray."))?;
        let socket = stream.entry("sockopt").or_insert_with(|| json!({})).as_object_mut()
            .ok_or_else(|| problem("Некорректные параметры сокета Xray."))?;
        // Hysteria's QUIC dialer must keep the provider/default resolution path.
        // Injecting ForceIP can make an otherwise working Happ profile time out.
        if proxy && !hysteria { socket.entry("domainStrategy").or_insert_with(|| json!("ForceIP")); }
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

fn wireguard_addresses(node:&Value)->Result<Vec<String>> {
    let strings=if let Some(value)=node["ip"].as_str(){vec![value]}else{list(node,"ip").iter().filter_map(Value::as_str).collect()};
    let mut addresses=Vec::new();
    for value in strings.into_iter().chain(node["ipv6"].as_str()) {
        for value in value.split(',').map(str::trim).filter(|value|!value.is_empty()) {
            let (host,prefix)=value.split_once('/').map_or((value,None),|(host,prefix)|(host,Some(prefix)));
            let ip=host.parse::<std::net::IpAddr>().map_err(|_|problem("Некорректный IP-адрес WireGuard."))?;
            let maximum=if ip.is_ipv4(){32}else{128};
            let prefix=prefix.map(|prefix|prefix.parse::<u8>()).transpose().map_err(|_|problem("Некорректный префикс WireGuard."))?.unwrap_or(maximum);
            if prefix>maximum{return Err(problem("Некорректный префикс WireGuard."));}
            addresses.push(format!("{ip}/{prefix}"));
        }
    }
    if addresses.is_empty(){return Err(problem("WireGuard требует хотя бы один локальный IP-адрес."));}Ok(addresses)
}

fn sing_proxy(node: &Value) -> Result<Value> {
    let input = text(node, "type");
    let kind = match input {
        "socks5" => "socks", "ss" => "shadowsocks",
        "vless" | "vmess" | "trojan" | "http" | "direct" | "hysteria2" | "tuic" | "anytls" | "wireguard" => input,
        _ => return Err(problem(format!("Неподдерживаемый тип VPN-профиля: {input}."))),
    };
    let mut output = json!({"type":kind,"tag":node["name"]});
    if kind == "direct" { return Ok(output); }
    if kind == "wireguard" {
        output["system"]=json!(false);output["address"]=json!(wireguard_addresses(node)?);output["private_key"]=node["private-key"].clone();
        if let Some(peers)=node.get("wireguard-peers"){output["peers"]=peers.clone();}
        else {
            output["peers"]=json!([{"address":text(node,"server").trim_matches(['[',']']),"port":node["port"],"public_key":node["public-key"],
                "allowed_ips":["0.0.0.0/0","::/0"]}]);
            if let Some(key)=node.get("pre-shared-key"){output["peers"][0]["pre_shared_key"]=key.clone();}
            if let Some(reserved)=node.get("reserved"){output["peers"][0]["reserved"]=reserved.clone();}
        }
        for (from,to) in [("mtu","mtu"),("listen-port","listen_port")] {if let Some(value)=node.get(from){output[to]=value.clone();}}
        return Ok(output);
    }
    let port = node["port"].as_f64().or_else(|| text(node, "port").parse().ok())
        .filter(|number| number.fract() == 0.0 && (1.0..=65535.0).contains(number))
        .ok_or_else(|| problem(format!("Профиль {kind} содержит некорректный порт VPN-сервера.")))? as u16;
    let address = match &node["server"] {
        Value::String(address) if !address.is_empty() => address.clone(),
        Value::Number(address) if address.as_u64().is_some() => address.to_string(),
        _ => return Err(problem("В профиле отсутствует адрес VPN-сервера.")),
    };
    let address=address.strip_prefix('[').and_then(|s|s.strip_suffix(']'))
        .and_then(|s|s.parse::<std::net::Ipv6Addr>().ok()).map(|ip|ip.to_string()).unwrap_or(address);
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
    if kind=="tuic" {
        for (from,to) in [("congestion-controller","congestion_control"),("udp-relay-mode","udp_relay_mode"),("udp-over-stream","udp_over_stream"),("zero-rtt-handshake","zero_rtt_handshake"),("heartbeat","heartbeat")] {
            if let Some(value)=node.get(from){output[to]=value.clone();}
        }
    }
    if kind=="anytls" {
        for key in ["idle-session-check-interval","idle-session-timeout","min-idle-session"] {if let Some(value)=node.get(key){output[key.replace('-',"_")]=value.clone();}}
    }
    if node["tls"] == true || matches!(kind, "trojan" | "hysteria2" | "tuic" | "anytls") {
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

#[cfg(test)]
fn convert_rules(profile: &Profile, full_tunnel: bool, vpn: &str) -> Result<(Vec<Value>, String)> {
    let (rules,final_route,_)=convert_rules_with_count(profile,full_tunnel,vpn)?;Ok((rules,final_route))
}
fn convert_rules_with_count(profile: &Profile, full_tunnel: bool, vpn: &str) -> Result<(Vec<Value>, String,usize)> {
    let mut rules = Vec::new();let mut user_rules=0;
    let provider=list(&profile.data,"morphocyte-provider-rules");
    let final_route = if full_tunnel { vpn } else { "DIRECT" }.to_owned();
    let raw=list(&profile.data,"rules");
    for entry in raw.iter().filter(|v|!provider.contains(v)).chain(raw.iter().filter(|v|provider.contains(v))) {
        let rule = entry.as_str().ok_or_else(|| problem("Некорректное правило маршрутизации."))?;
        if rule.trim_start().starts_with('#') { continue; }
        let parts = rule.split(',').map(str::trim).collect::<Vec<_>>();
        // The application switch owns the fallback route. Imported catch-all
        // rules are hidden in the editor and must neither override that choice
        // nor hide explicit rules appearing later in an existing profile.
        if matches!(parts.first(), Some(&"MATCH" | &"FINAL")) { continue; }
        if parts.len() < 3 { return Err(problem("Неполное правило маршрутизации.")); }
        let field = match parts[0] {
            "GEOSITE" | "GEOIP" => "morphocyte-geo", "DOMAIN-REGEX" => "domain_regex",
            "DOMAIN" => "domain", "DOMAIN-SUFFIX" => "domain_suffix", "DOMAIN-KEYWORD" => "domain_keyword",
            "PROCESS-NAME" => "process_name", "PROCESS-PATH" => "process_path",
            "IP-CIDR" | "IP-CIDR6" => "ip_cidr", "SRC-IP-CIDR" => "source_ip_cidr",
            _ => return Err(problem(format!("Тип правила \"{}\" ещё не перенесён.", parts[0]))),
        };
        if !full_tunnel || matches!(parts[2], "VPN" | "DIRECT" | "REJECT" | "REJECT-DROP") {
            let mut converted = rule_target(if parts[2] == "VPN" { vpn } else { parts[2] });
            if field == "morphocyte-geo" {
                converted[field] = json!(format!("{}:{}",parts[0].to_ascii_lowercase(),parts[1]));
            } else { converted[field] = json!([parts[1]]); }
            if !provider.contains(entry){user_rules+=1;}
            rules.push(converted);
        }
    }
    Ok((rules, final_route,user_rules))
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

#[derive(Clone, Copy, PartialEq)]
enum Purpose { Connect, Probe, CheckAll, CheckRoutes }

// A shared queue keeps at most two short-lived validators alive, even for
// large subscriptions. Do not start further checks following a failure.
fn check_bridges(paths: &[PathBuf], check: impl Fn(&Path) -> Result<()> + Sync) -> Result<()> {
    if paths.len() <= 1 { return paths.iter().try_for_each(|path| check(path)); }
    let pending = std::sync::Mutex::new(paths.iter());
    let stop = AtomicBool::new(false);
    let worker = || -> Result<()> {
        while !stop.load(Ordering::Acquire) {
            let Some(path) = pending.lock().expect("validation queue").next() else { break };
            if let Err(error) = check(path) {
                stop.store(true, Ordering::Release);
                return Err(error);
            }
        }
        Ok(())
    };
    thread::scope(|scope| {
        let other = scope.spawn(worker);
        let result = worker();
        let second = other.join().map_err(|_| problem("Прервалась проверка конфигурации Xray."))?;
        result.and(second)
    })
}

impl Session {
    pub(crate) fn start(root: &Path, profile: &Profile, selected: &str, tunnel: bool, full_tunnel: bool) -> Result<Self> {
        Self::prepare(root, profile, selected, tunnel, full_tunnel, Purpose::Connect,
            tunnel.then(super::physical_uplink).flatten())
    }

    pub(crate) fn start_probe(root: &Path, source: &Profile, nodes: &[&Value], uplink: Option<&str>) -> Result<Self> {
        let profile = Profile { data:json!({"proxies":nodes,"morphocyte-sing-box":source.data["morphocyte-sing-box"],"morphocyte-routing":source.data["morphocyte-routing"],"morphocyte-tunnel":source.data["morphocyte-tunnel"],"dns":source.data["dns"]}) };
        Self::prepare(root, &profile, "", false, false, Purpose::Probe, uplink.map(str::to_owned))
    }

    pub(crate) fn validate_tunnel(root: &Path, profile: &Profile) -> Result<()> {
        // Both modes have the same Xray graph: validation includes every
        // server, with the same uplink. Only the sing-box routes change.
        let uplink = super::physical_uplink();
        Self::prepare(root, profile, "", true, false, Purpose::CheckAll, uplink.clone())?;
        Self::prepare(root, profile, "", true, true, Purpose::CheckRoutes, uplink)?;
        Ok(())
    }

    fn prepare(root: &Path, profile: &Profile, selected: &str, tunnel: bool, full_tunnel: bool,
        purpose: Purpose, uplink: Option<String>) -> Result<Self> {
        let start = matches!(purpose, Purpose::Connect | Purpose::Probe);
        let probe_only = purpose == Purpose::Probe;
        let mut groups = group_outbounds(profile, selected)?;
        let servers = profile.servers();
        let limit_to_routes = start && (tunnel || !selected.is_empty());
        let first = servers.first().map(|node| text(node, "name")).unwrap_or("DIRECT");
        let selected = if selected.is_empty() { first } else { selected };
        let vpn = if groups.iter().any(|group| text(group, "tag") == "VPN") { "VPN".to_owned() }
            else { groups.first().map(|group| text(group, "tag")).unwrap_or(selected).to_owned() };
        let (custom, final_route,user_rule_count) = if tunnel { convert_rules_with_count(profile, full_tunnel, &vpn)? } else { (vec![], "DIRECT".into(),0) };
        let needed = limit_to_routes.then(|| retain_routed_groups(&mut groups,
            [selected, final_route.as_str()].into_iter().chain(custom.iter().filter_map(|rule| rule["outbound"].as_str()))));
        let included = |node: &Value| needed.as_ref().is_none_or(|tags| tags.contains(text(node, "name")));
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
        let lease = Some(super::session_files::create(&directory)?);
        let mut session = Self { engines: vec![], directory, lease, controller: api, speed, probe, uplink };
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
            xray_configs.insert(0, (None, json!({"log":{"loglevel":"error"},"inbounds":xray_inbounds,"outbounds":xray_outbounds,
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
            "dns":super::compat::dns(profile)?,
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
        super::tunnel::configure(root,profile,&mut config,selected,tunnel,full_tunnel,base_rule_count,user_rule_count)?;
        // Since sing-box 1.13 WireGuard is an endpoint, not an outbound.
        let endpoints=config["outbounds"].as_array_mut().expect("outbounds").iter_mut()
            .filter(|value|text(value,"type")=="wireguard").map(|value|std::mem::take(value)).collect::<Vec<_>>();
        config["outbounds"].as_array_mut().expect("outbounds").retain(|value|!value.is_null());
        if !endpoints.is_empty(){if config["endpoints"].is_null(){config["endpoints"]=json!([]);}config["endpoints"].as_array_mut().expect("endpoints").extend(endpoints);}
        let tun_tags=list(&config,"inbounds").iter().filter(|v|text(v,"type")=="tun").map(|v|v["tag"].clone()).collect::<Vec<_>>();
        if tun_tags.len()>1 {for rule in config["route"]["rules"].as_array_mut().expect("native rules"){if rule.get("process_path_regex").is_some()&&rule["inbound"]==json!(["atlas-tun"]){rule["inbound"]=json!(tun_tags);}}}
        super::geo::configure(root,profile,&mut config)?;
        let main = session.write_config("sing-box.json", &config)?;
        let mut bridge_paths = Vec::new();
        let mut waiting_bridges = Vec::new();
        if purpose != Purpose::CheckRoutes && let Some(dns_port) = dns_port {
            for (index, (name, config)) in xray_configs.iter_mut().enumerate() {
                configure_xray_dns(config, dns_port, session.uplink.as_deref())?;
                super::geo::xray(root,&session.directory,profile,config)?;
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
            check_bridges(&bridge_paths, |path| validate(&xray, &["run","-test","-config"], path))?;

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
                    return Err(engine.failure(status));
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

    #[cfg(test)]
    pub(crate) fn abort_for_test(&mut self) {for engine in &mut self.engines{let _=engine.child.kill();let _=engine.child.wait();}}

    pub(crate) fn failure(&mut self) -> Box<dyn std::error::Error+Send+Sync> {
        for engine in &mut self.engines {
            match engine.child.try_wait() {
                Ok(Some(status)) => return engine.failure(status),
                Err(_) => return problem("Не удалось проверить состояние процесса ядра."),
                _ => {}
            }
        }
        problem("Ядро VPN завершилось.")
    }

    pub(crate) fn diagnostics(&self) -> Vec<Value> {
        self.engines.iter().map(|engine| json!({"engine":engine.name,
            "errors":*engine.errors.lock().unwrap_or_else(|e| e.into_inner())})).collect()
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
    let mut child = Command::new(executable).env("XRAY_LOCATION_ASSET",config.parent().unwrap_or(Path::new(".")))
        .args(arguments).arg(config).creation_flags(NO_WINDOW)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()?;
    let mut stderr=child.stderr.take().expect("piped validation stderr");
    let reader=thread::spawn(move || {
        let mut bytes=Vec::new();
        let _=(&mut stderr).take(8192).read_to_end(&mut bytes);
        let _=io::copy(&mut stderr,&mut io::sink());
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let deadline=Instant::now()+Duration::from_secs(12);
    let status=loop {
        if let Some(status)=child.try_wait()? {break status;}
        if Instant::now()>=deadline {let _=child.kill();let _=child.wait();let _=reader.join();return Err(problem("Ядро не завершило проверку профиля за 12 секунд."));}
        thread::sleep(Duration::from_millis(10));
    };
    let detail=reader.join().unwrap_or_default();
    #[cfg(test)]
    if std::env::var_os("ATLAS_CORE_DIAGNOSTICS").is_some() {eprintln!("{detail}");}
    if !status.success() {
        let lower=detail.to_ascii_lowercase();
        let reason=if lower.contains("geosite") || lower.contains("geoip") {"Проверь геобазу и названия её категорий."}
            else if lower.contains("encryption") {"Неподдерживаемые параметры шифрования VLESS."}
            else if lower.contains("uuid") {"Некорректный UUID сервера."}
            else if lower.contains("unknown field") {"В профиле есть поле, которого нет в установленном ядре."}
            else if lower.contains("unsupported") || lower.contains("unknown protocol") {"Неподдерживаемый протокол или транспорт."}
            else {"Проверь параметры протокола и транспорта у провайдера."};
        return Err(problem(format!("{} отклонил профиль. {reason}", executable.file_name().unwrap_or_default().to_string_lossy())));
    }
    Ok(())
}

fn spawn(executable: &Path, arguments: &[&str], config: &Path) -> Result<Engine> {
    let mut command=Command::new(executable);
    command.env("XRAY_LOCATION_ASSET",config.parent().unwrap_or(Path::new("."))).args(arguments).arg(config).creation_flags(NO_WINDOW)
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child=command.spawn()?;
    match crate::desktop::attach_backend(&child) {
        Ok(job) => {
            let mut engine = Engine { _job:Some(job), errors:Default::default(), readers:Vec::new(), child,
                name:executable.file_name().unwrap_or_default().to_string_lossy().into_owned() };
            if let Some(output) = engine.child.stdout.take() { engine.readers.push(super::diagnostics::collect(output,engine.errors.clone())?); }
            if let Some(output) = engine.child.stderr.take() { engine.readers.push(super::diagnostics::collect(output,engine.errors.clone())?); }
            Ok(engine)
        },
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
    fn ipv6_uri_hosts_are_not_passed_to_the_core_with_url_brackets() {
        for link in ["vless://00000000-0000-4000-8000-000000000001@[2001:db8::1]:443",
            "socks5://user:pass@[2001:db8::1]:1080","ss://YWVzLTEyOC1nY206cGFzcw@[2001:db8::1]:8388"] {
            let profile=Profile::parse(link).unwrap();
            assert_eq!(sing_proxy(profile.servers()[0]).unwrap()["server"],"2001:db8::1");
        }
    }

    #[test]
    fn uri_credentials_encryption_and_grpc_options_are_not_lost() {
        let link="hy2://example.test:443?auth=user%3Apass&fm=%7B%7D";
        let node=Profile::parse(link).unwrap();
        assert_eq!(text(node.servers()[0],"type"),"xray");
        assert_eq!(xray_link(link).unwrap()["streamSettings"]["hysteriaSettings"]["auth"],"user:pass");
        let link="vless://00000000-0000-4000-8000-000000000001@example.test:443?encryption=mlkem768x25519plus.test&type=grpc&mode=multi&authority=grpc.example";
        let node=Profile::parse(link).unwrap();assert_eq!(text(node.servers()[0],"type"),"xray");
        let raw=xray_link(link).unwrap();assert_eq!(raw["settings"]["vnext"][0]["users"][0]["encryption"],"mlkem768x25519plus.test");
        assert_eq!(raw["streamSettings"]["grpcSettings"]["authority"],"grpc.example");
    }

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

    #[test]
    fn protocol_labels_distinguish_real_balancers_from_single_servers() {
        let node = |config:Value| json!({"xray-json":config.to_string()});
        let vless = json!({"protocol":"vless","streamSettings":{"network":"grpc","security":"reality"}});
        assert_eq!(xray_label(&node(json!({"outbounds":[{"protocol":"freedom"},vless,{"protocol":"dns"}]}))),"VLESS / GRPC / REALITY / JSON");
        assert_eq!(xray_label(&node(json!({"outbounds":[{"protocol":"hysteria","settings":{"version":2},"streamSettings":{"security":"tls"}}]}))),"HYSTERIA2 / QUIC / TLS / JSON");
        assert_eq!(xray_label(&node(json!({"routing":{"balancers":[{"tag":"auto"}]},"outbounds":[vless]}))),"XRAY / АВТО / JSON");
        assert_eq!(xray_label(&node(json!({"outbounds":[vless,vless]}))),"XRAY / JSON");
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
        let mut labels = std::collections::BTreeMap::new();
        for server in profile.servers() {
            if text(server,"type") == "xray-profile" {
                *labels.entry(xray_label(server)).or_insert(0usize) += 1;
            }
        }
        println!("Validated {count} subscription profiles, label counts {labels:?}");
    }

    #[test]
    #[ignore]
    fn inventory_hysteria_profiles_for_audit() {
        let path=PathBuf::from(std::env::var_os("ATLAS_HY2_PROFILE").expect("profile"));let profile=Profile::parse(&fs::read_to_string(&path).unwrap()).unwrap();
        let rows=hysteria_audit_nodes(&profile);assert!(!rows.is_empty());
        fs::write(std::env::var_os("ATLAS_HY2_INVENTORY").expect("inventory"),serde_json::to_vec_pretty(&json!({"totalServers":profile.servers().len(),"hysteria":rows})).unwrap()).unwrap();println!("Hysteria profiles: {}",rows.len());
    }
    fn hysteria_audit_nodes(profile:&Profile)->Vec<Value> {
        fn contains(value:&Value)->bool {match value {Value::Object(o)=>o.iter().any(|(key,value)|((key=="type"||key=="protocol")&&value.as_str().is_some_and(|s|matches!(s.to_ascii_lowercase().as_str(),"hysteria"|"hysteria2"|"hy2")))||contains(value)),Value::Array(a)=>a.iter().any(contains),_=>false}}
        profile.servers().iter().enumerate().filter(|(_,node)|contains(node)||["xray-json","xray-outbound"].iter().any(|key|node[*key].as_str().and_then(|s|serde_json::from_str::<Value>(s).ok()).is_some_and(|v|contains(&v)))).map(|(index,node)|json!({"index":index,"name":node["name"]})).collect()
    }
    #[test]
    #[ignore]
    fn verify_every_hysteria_with_scoped_real_tun() {
        use windows::Win32::NetworkManagement::IpHelper::GetBestInterface;
        fn best(ip:&str)->u32 {let address:std::net::Ipv4Addr=ip.parse().unwrap();let mut index=0;assert_eq!(unsafe{GetBestInterface(u32::from_ne_bytes(address.octets()),&mut index)},0);index}
        assert_eq!(std::env::var("ATLAS_SCOPED_TUN_AUTHORIZED").as_deref(),Ok("1"));
        let root=PathBuf::from(std::env::var_os("ATLAS_CHECK_BACKEND").expect("backend"));
        let original=Profile::parse(&fs::read_to_string(std::env::var_os("ATLAS_HY2_PROFILE").expect("profile")).unwrap()).unwrap();
        let targets:Value=serde_json::from_slice(&fs::read(root.join("targets.json")).unwrap()).unwrap();
        let mut rows=hysteria_audit_nodes(&original);assert!(!rows.is_empty());
        if let Ok(limit)=std::env::var("ATLAS_HY2_LIMIT"){rows.truncate(limit.parse().unwrap());}
        if let Ok(filter)=std::env::var("ATLAS_HY2_FILTER"){rows.retain(|row|filter.split(',').any(|v|v.parse::<u64>().ok()==row["index"].as_u64()));}
        let baseline=list(&targets,"protectedIpv4").iter().filter_map(Value::as_str).chain(["9.9.9.9"]).map(|ip|(ip.to_owned(),best(ip))).collect::<Vec<_>>();
        let routes=list(&targets,"sites").iter().map(|v|json!(format!("{}/32",text(v,"ip")))).collect::<Vec<_>>();assert_eq!(routes.len(),3);
        let mut results=Vec::new();
        for node in &rows {
            let selected=text(node,"name");
            for full in [false,true] {
                let mut profile=original.clone();
                if profile.data["morphocyte-tunnel"].is_null(){profile.data["morphocyte-tunnel"]=json!({});}
                // Real Windows TUN, scoped to only the three test destinations.
                // Happ keeps the default routes, native DNS and ChatGPT exit IP.
                for (key,value)in json!({"address":["172.30.198.1/30"],"route_address":routes,"route_exclude_address":[],"strict_route":false,"dns_mode":"disabled","auto_route":true}).as_object().unwrap(){profile.data["morphocyte-tunnel"][key]=value.clone();}
                if !profile.data["morphocyte-tunnel"]["inbounds"].is_null(){panic!("Review provider-specific TUN inputs before audit");}
                let mut explicit=list(&original.data,"rules").to_vec();
                let test_rules=list(&targets,"sites").iter().flat_map(|v|[json!(format!("DOMAIN,{},VPN",text(v,"host"))),json!(format!("IP-CIDR,{}/32,VPN",text(v,"ip")))]).collect::<Vec<_>>();
                explicit.splice(0..0,test_rules);profile.set_rules(&explicit);
                let started=Instant::now();let session=match Session::start(&root,&profile,selected,true,full) {
                    Ok(session)=>session,Err(error)=>{results.push(json!({"index":node["index"],"name":selected,"full":full,"startError":error.to_string()}));fs::write(root.join("results.json"),serde_json::to_vec_pretty(&results).unwrap()).unwrap();continue;}
                };
                let interface=super::super::adapters().into_iter().find(|row|row.up&&row.name=="MorphocyteTUN").expect("real TUN interface");
                assert!(baseline.iter().all(|(ip,index)|best(ip)==*index),"management/default route changed");
                assert!(list(&targets,"sites").iter().all(|v|best(text(v,"ip"))==interface.index),"test traffic does not enter the real TUN");
                let ping=session.latency(selected).ok();let before=session.api("connections").unwrap_or(Value::Null);let mut requests=Vec::new();
                for site in list(&targets,"sites") {
                    let url=format!("https://{}{}",text(site,"host"),text(site,"path"));let resolve=format!("{}:443:{}",text(site,"host"),text(site,"ip"));
                    let response=Command::new(r"C:\Windows\System32\curl.exe").args(["--silent","--noproxy","*","--ipv4","--resolve",&resolve,"--output","NUL","--connect-timeout","4","--max-time","8","--write-out","%{http_code} %{time_total}",&url]).creation_flags(NO_WINDOW).output().unwrap();
                    requests.push(json!({"site":site["host"],"exit":response.status.code(),"result":String::from_utf8_lossy(&response.stdout),"ok":response.status.success()&&response.stdout.starts_with(b"2")}));
                }
                let after=session.api("connections").unwrap_or(Value::Null);
                results.push(json!({"index":node["index"],"name":selected,"full":full,"pingMs":ping,"requests":requests,"tunInterfaceIndex":interface.index,"downloadBefore":before["downloadTotal"],"downloadAfter":after["downloadTotal"],"elapsedSeconds":started.elapsed().as_secs_f64(),"managementRoutesPreserved":baseline.iter().all(|(ip,index)|best(ip)==*index)}));
                fs::write(root.join("results.json"),serde_json::to_vec_pretty(&results).unwrap()).unwrap();drop(session);thread::sleep(Duration::from_millis(700));
                assert!(baseline.iter().all(|(ip,index)|best(ip)==*index));println!("Completed Hysteria index {}, full={full}",node["index"]);
            }
        }
        fs::write(root.join("complete.json"),serde_json::to_vec_pretty(&json!({"profiles":rows.len(),"scenarios":results.len(),"startupFailures":results.iter().filter(|v|v.get("startError").is_some()).count(),"failedRequests":results.iter().flat_map(|v|list(v,"requests")).filter(|v|v["ok"]!=true).count()})).unwrap()).unwrap();
    }

    #[test]
    #[ignore]
    fn verify_real_system_tun_https_and_hysteria() {
        assert_eq!(std::env::var("ATLAS_REAL_TUN_AUTHORIZED").as_deref(),Ok("1"),"explicit isolated TUN runner required");
        let root=PathBuf::from(std::env::var_os("ATLAS_CHECK_BACKEND").expect("isolated backend"));
        let input=fs::read_to_string(std::env::var_os("ATLAS_REAL_TUN_PROFILE").expect("cached profile")).unwrap();
        let original=Profile::parse(&input).unwrap();let mut report=Vec::new();
        for index in [23usize,26,31] {
            let selected=text(original.servers()[index],"name").to_owned();
            for mode in ["provider-full","system-dns-full","system-dns-rules"] {
                let mut profile=original.clone();
                if mode.starts_with("system-dns") {for key in ["morphocyte-routing","morphocyte-tunnel","dns"] {profile.data.as_object_mut().unwrap().remove(key);}}
                profile.data.as_object_mut().unwrap().remove("morphocyte-provider-rules");
                profile.set_rules(&[json!("PROCESS-NAME,ChatGPT.exe,VPN"),json!("PROCESS-NAME,codex.exe,VPN"),json!("DOMAIN,www.gstatic.com,VPN"),json!("DOMAIN,example.com,VPN"),json!("DOMAIN,www.youtube.com,VPN")]);
                let session=match Session::start(&root,&profile,&selected,true,mode!="system-dns-rules") {
                    Ok(session)=>session,Err(error)=>{report.push(json!({"index":index,"mode":mode,"startError":error.to_string()}));fs::write(root.join("real-tun-results.json"),serde_json::to_vec_pretty(&report).unwrap()).unwrap();continue;}
                };
                let ping=session.latency(&selected).ok();
                let before=session.api("connections").unwrap_or(Value::Null);
                let mut replies=Vec::new();
                for url in ["https://www.gstatic.com/generate_204","https://example.com/","https://www.youtube.com/generate_204"] {
                    let output=Command::new(r"C:\Windows\System32\curl.exe").args(["--silent","--noproxy","*","--output","NUL","--connect-timeout","4","--max-time","8","--write-out","%{http_code} %{time_total}",url]).creation_flags(NO_WINDOW).output().unwrap();
                    replies.push(json!({"url":url,"exit":output.status.code(),"result":String::from_utf8_lossy(&output.stdout),"ok":output.status.success()&&output.stdout.starts_with(b"2")}));
                }
                let after=session.api("connections").unwrap_or(Value::Null);
                let control=list(&after,"connections").iter().filter(|v|["chatgpt.exe","codex.exe"].iter().any(|name|text(&v["metadata"],"processPath").to_ascii_lowercase().ends_with(name)||text(&v["metadata"],"process").eq_ignore_ascii_case(name))).map(|v|json!({"process":v["metadata"]["process"],"rule":v["rule"],"chains":v["chains"]})).collect::<Vec<_>>();
                let row=json!({"index":index,"mode":mode,"pingMs":ping,"requests":replies,"downloadBefore":before["downloadTotal"],"downloadAfter":after["downloadTotal"],"controlConnections":control});
                report.push(row);fs::write(root.join("real-tun-results.json"),serde_json::to_vec_pretty(&report).unwrap()).unwrap();
                println!("Completed real TUN index {index}, {mode}");drop(session);thread::sleep(Duration::from_secs(2));
            }
        }
        if std::env::var_os("ATLAS_TUN_HOLD").is_some() {
            let selected=text(original.servers()[5],"name").to_owned();let mut safe=original.clone();
            safe.set_rules(&[json!("PROCESS-NAME,ChatGPT.exe,VPN"),json!("PROCESS-NAME,codex.exe,VPN")]);
            let session=Session::start(&root,&safe,&selected,true,true).unwrap();
            fs::write(root.join("checks-complete.flag"),b"safe VPN held until release.flag").unwrap();
            let deadline=Instant::now()+Duration::from_secs(600);
            while Instant::now()<deadline&&!root.join("release.flag").exists(){thread::sleep(Duration::from_millis(200));}
            drop(session);
        }
        assert!(report.iter().all(|r|r["pingMs"].is_number()&&r["requests"].as_array().unwrap().iter().all(|v|v["ok"]==true)),"inspect isolated real-tun-results.json");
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

        fn responder(body: &'static str) -> (u16, Arc<AtomicBool>, thread::JoinHandle<()>) {
            let listener = bind_port().unwrap();
            let port = port(&listener).unwrap();
            listener.set_nonblocking(true).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = stop.clone();
            let task = thread::spawn(move || {
                while !stopped.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            stream.set_nonblocking(false).unwrap();
                            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                            let mut reader = BufReader::new(stream);
                            let mut line = String::new();
                            while reader.read_line(&mut line).unwrap_or(0)>0 {
                                if line.ends_with("\r\n\r\n") { break; }
                                if line.len()>8192 { break; }
                            }
                            if line.starts_with("CONNECT ") {
                                reader.get_mut().write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").unwrap();
                                line.clear();
                                while reader.read_line(&mut line).unwrap_or(0)>0 {
                                    if line.ends_with("\r\n\r\n") || line.len()>8192 { break; }
                                }
                            }
                            let _ = write!(reader.get_mut(),"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
                        }
                        Err(error) if error.kind()==io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
                        Err(error) => panic!("{error}"),
                    }
                }
            });
            (port,stop,task)
        }
    #[test]
    #[ignore]
    fn bundled_core_routes_only_explicit_targets_when_full_traffic_is_off() {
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
            let api_listener=bind_port().unwrap();let api_port=port(&api_listener).unwrap();let api_secret=random_token().unwrap();
            let config=json!({"log":{"level":"error"},
                "inbounds":[{"type":"http","tag":"test-in","listen":"127.0.0.1","listen_port":proxy_port}],
                "outbounds":[{"type":"direct","tag":"DIRECT"},{"type":"http","tag":"VPN","server":"127.0.0.1","server_port":vpn_port}],
                "route":{"rules":rules,"final":final_route},"experimental":{"clash_api":{"external_controller":format!("127.0.0.1:{api_port}"),"secret":api_secret}}});
            let file=directory.join(format!("{full}.json"));
            fs::write(&file,serde_json::to_vec(&config).unwrap()).unwrap();
            let executable=root.join("ThirdPartySource/Engine/sing-box.exe");
            validate(&executable,&["check","-c"],&file).unwrap();
            drop(listener);drop(api_listener);
            let _core=spawn(&executable,&["run","-c"],&file).unwrap();
            let controller=Controller::new(api_port,api_secret);
            let address=SocketAddr::from(([127,0,0,1],proxy_port));
            let deadline=Instant::now()+Duration::from_secs(5);
            while TcpStream::connect_timeout(&address,Duration::from_millis(20)).is_err()||controller.api("version").is_err() {
                assert!(Instant::now()<deadline,"test core did not start");
                thread::sleep(Duration::from_millis(20));
            }
            let agent=ureq::Agent::new_with_config(ureq::config::Config::builder()
                .proxy(Some(ureq::Proxy::new(&format!("http://127.0.0.1:{proxy_port}")).unwrap()))
                .timeout_global(Some(Duration::from_secs(3))).max_idle_connections(0).build());
            let fetch=|host:&str| agent.get(format!("http://{host}:{direct_port}/test")).call().unwrap_or_else(|error|panic!("{host}: {error}"))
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
    #[ignore]
    fn custom_tunnel_dns_policy_is_applied_by_the_bundled_core() {
        let root=PathBuf::from(std::env::var_os("ATLAS_CHECK_BACKEND").expect("isolated backend"));
        let (direct_port,direct_stop,direct_task)=responder("direct");let (vpn_port,vpn_stop,vpn_task)=responder("vpn");
        let profile=Profile{data:json!({"proxies":[{"name":"selected","type":"http","server":"127.0.0.1","port":vpn_port}],"rules":["DOMAIN,direct.invalid,DIRECT"],"morphocyte-tunnel":{
            "outbounds":[{"type":"socks","tag":"proxy","server":"127.0.0.1","server_port":10808},{"type":"block","tag":"block"}],
            "dns":{"servers":[{"type":"hosts","tag":"hosts","predefined":{"direct.invalid":["127.0.0.1"],"ordinary.invalid":["127.0.0.1"]}}],"final":"hosts"},
            "route":{"rules":[{"domain":["routed.invalid"],"outbound":"proxy"},{"domain":["blocked.invalid"],"outbound":"block"}],"final":"proxy"}
        }})};
        for full in [false,true] {
            let mut session=Session::prepare(&root,&profile,"selected",true,full,Purpose::CheckAll,super::super::physical_uplink()).unwrap();
            let path=session.directory.join("sing-box.json");let mut config:Value=serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();let listener=bind_port().unwrap();let port=port(&listener).unwrap();let mut reservations=Vec::new();
            for input in config["inbounds"].as_array_mut().unwrap().iter_mut().filter(|v|v.get("listen_port").is_some()){let reserved=bind_port().unwrap();input["listen_port"]=json!(reserved.local_addr().unwrap().port());reservations.push(reserved);}
            let api=bind_port().unwrap();session.controller.port=api.local_addr().unwrap().port();config["experimental"]["clash_api"]["external_controller"]=json!(format!("127.0.0.1:{}",session.controller.port));reservations.push(api);
            // Only the OS interface is substituted; production DNS, outbound graph,
            // rule ordering and controller all come from Session::prepare above.
            for input in config["inbounds"].as_array_mut().unwrap(){if input["tag"]=="atlas-tun"{*input=json!({"type":"http","tag":"atlas-tun","listen":"127.0.0.1","listen_port":port});}}
            config["route"]["auto_detect_interface"]=json!(false);config["route"].as_object_mut().unwrap().remove("default_interface");fs::write(&path,serde_json::to_vec(&config).unwrap()).unwrap();
            let executable=root.join("ThirdPartySource/Engine/sing-box.exe");validate(&executable,&["check","-c"],&path).unwrap();drop(listener);drop(reservations);session.engines.push(spawn(&executable,&["run","-c"],&path).unwrap());
            let deadline=Instant::now()+Duration::from_secs(5);while session.api("version").is_err(){assert!(Instant::now()<deadline);thread::sleep(Duration::from_millis(20));}
            let agent=ureq::Agent::new_with_config(ureq::config::Config::builder().proxy(Some(ureq::Proxy::new(&format!("http://127.0.0.1:{port}")).unwrap())).timeout_global(Some(Duration::from_secs(3))).max_idle_connections(0).build());
            let fetch=|host:&str|agent.get(format!("http://{host}:{direct_port}/test")).call();
            assert_eq!(fetch("direct.invalid").unwrap().body_mut().read_to_string().unwrap(),"direct");
            assert_eq!(fetch("routed.invalid").unwrap().body_mut().read_to_string().unwrap(),"vpn");
            assert!(fetch("blocked.invalid").is_err());
            assert_eq!(fetch("ordinary.invalid").unwrap().body_mut().read_to_string().unwrap(),if full{"vpn"}else{"direct"});
        }
        direct_stop.store(true,Ordering::Release);vpn_stop.store(true,Ordering::Release);direct_task.join().unwrap();vpn_task.join().unwrap();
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
            {"protocol":"blackhole"},
            {"protocol":"hysteria","streamSettings":{"sockopt":{"domainStrategy":"UseIPv4"}}},
            {"protocol":"vless"}
        ]});
        configure_xray_dns(&mut config, 20100, Some("Ethernet")).unwrap();
        assert_eq!(config["outbounds"][0]["streamSettings"]["sockopt"]["interface"], "Ethernet");
        assert!(config["outbounds"][0]["streamSettings"]["sockopt"].get("domainStrategy").is_none());
        assert_eq!(config["outbounds"][3]["streamSettings"]["sockopt"]["domainStrategy"],"UseIPv4");
        assert_eq!(config["outbounds"][4]["streamSettings"]["sockopt"]["domainStrategy"],"ForceIP");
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
    fn bridge_validation_is_bounded_and_propagates_failures() {
        use std::sync::atomic::AtomicUsize;
        let paths = (0..50).map(|i| PathBuf::from(i.to_string())).collect::<Vec<_>>();
        let count = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let active = AtomicUsize::new(0);
        check_bridges(&paths, |_| {
            count.fetch_add(1,Ordering::SeqCst);
            peak.fetch_max(active.fetch_add(1,Ordering::SeqCst)+1,Ordering::SeqCst);
            thread::sleep(Duration::from_millis(1));
            active.fetch_sub(1,Ordering::SeqCst);
            Ok(())
        }).unwrap();
        assert_eq!(count.into_inner(),50);
        assert!(peak.into_inner() <= 2);
        assert!(check_bridges(&paths, |_| Err(problem("invalid"))).is_err());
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
    #[ignore]
    fn repeated_core_sessions_release_handles_and_runtime_files() {
        use windows::Win32::System::Threading::{GetCurrentProcess,GetProcessHandleCount};
        fn handles()->u32 {let mut count=0;unsafe{GetProcessHandleCount(GetCurrentProcess(),&mut count).unwrap();}count}
        let root=PathBuf::from(std::env::var_os("ATLAS_CHECK_BACKEND").expect("isolated backend"));
        let profile=Profile::parse(&json!({"remarks":"local","outbounds":[{"protocol":"freedom"}]}).to_string()).unwrap();
        let mut baseline=0;
        for cycle in 0..24 {
            let session=Session::start_probe(&root,&profile,&profile.servers(),None).unwrap();
            assert!(session.api("version").is_ok());
            let probe=session.prober().unwrap();
            for _ in 0..2 {
                let bridge=probe.bridges.values().next().unwrap().start(None).unwrap();drop(bridge);
            }
            let stopped=AtomicBool::new(true);assert!(probe.latency("local",Some(&stopped)).is_err());
            drop(probe);let directory=session.directory.clone();drop(session);assert!(!directory.exists());
            let current=handles();if cycle==3 {baseline=current;}
            if cycle>=3 {assert!(current<=baseline+6,"handle count grew: {baseline} -> {current}");}
            println!("cycle={} handles={current}",cycle+1);
        }
        assert!(!root.join(".runtime-native").read_dir().unwrap().next().is_some());
    }

    #[test]
    fn identifies_port_exhaustion_inside_the_http_error() {
        let error = io::Error::other(ureq::Error::Io(io::Error::from_raw_os_error(10055)));
        assert!(socket_exhausted(&error));
        assert!(!socket_exhausted(&io::Error::from_raw_os_error(10061)));
    }
}

#[cfg(test)]
mod transport_integration_tests {
    use super::*;
    use std::io::Write;
    #[test]
    #[ignore]
    fn tuic_and_anytls_carry_real_requests_and_fail_when_their_server_stops() {
        let root=PathBuf::from(std::env::var_os("ATLAS_CHECK_BACKEND").expect("isolated backend"));
        let executable=root.join("ThirdPartySource/Engine/sing-box.exe");
        let output=Command::new(&executable).args(["generate","tls-keypair","localhost"]).creation_flags(NO_WINDOW).output().unwrap();
        assert!(output.status.success());let output=String::from_utf8(output.stdout).unwrap();
        let mut certificate=Vec::new();let mut key=Vec::new();let mut section=0;
        for line in output.lines() {
            if line.starts_with("-----BEGIN "){section=if line.contains("CERTIFICATE"){1}else{2};}
            if section==1{certificate.push(line);}else if section==2{key.push(line);}
            if line.starts_with("-----END "){section=0;}
        }
        assert!(!certificate.is_empty()&&!key.is_empty());
        for kind in ["tuic","anytls"] {
            let directory=root.join(format!("local-{kind}-{}",&random_token().unwrap()[..10]));fs::create_dir(&directory).unwrap();
            let target=TcpListener::bind("127.0.0.1:0").unwrap();target.set_nonblocking(true).unwrap();let target_port=target.local_addr().unwrap().port();
            let stopped=Arc::new(AtomicBool::new(false));let stop=stopped.clone();
            let responder=thread::spawn(move || {while !stop.load(Ordering::Acquire) {
                if let Ok((mut stream,_))=target.accept(){stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();let mut buffer=[0;2048];let _=stream.read(&mut buffer);
                    let _=stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\ntransport-ok");}
                else {thread::sleep(Duration::from_millis(10));}
            }});
            let reserved=bind_port().unwrap();let server_port=port(&reserved).unwrap();drop(reserved);
            let users=if kind=="tuic" {json!([{"uuid":"00000000-0000-4000-8000-000000000001","password":"test"}])}else{json!([{"name":"local","password":"test"}])};
            let tls=json!({"enabled":true,"certificate":certificate,"key":key,"alpn":["h3"]});
            let server_config=json!({"log":{"level":"error"},"inbounds":[{"type":kind,"listen":"127.0.0.1","listen_port":server_port,"users":users,"tls":tls}],
                "outbounds":[{"type":"direct","tag":"direct"}],"dns":{"servers":[{"type":"hosts","tag":"local","predefined":{"target.invalid":["127.0.0.1"]}}],"final":"local"},
                "route":{"final":"direct","default_domain_resolver":"local"}});
            let path=directory.join("server.json");fs::write(&path,server_config.to_string()).unwrap();validate(&executable,&["check","-c"],&path).unwrap();
            let server=spawn(&executable,&["run","-c"],&path).unwrap();
            let authority=if kind=="tuic"{"00000000-0000-4000-8000-000000000001:test"}else{"test"};
            let profile=Profile::parse(&format!("{kind}://{authority}@127.0.0.1:{server_port}?sni=localhost&insecure=1&alpn=h3#local")).unwrap();
            let reserved=bind_port().unwrap();let client_port=port(&reserved).unwrap();drop(reserved);
            let client_config=json!({"log":{"level":"error"},"inbounds":[{"type":"http","listen":"127.0.0.1","listen_port":client_port}],
                "outbounds":[sing_proxy(profile.servers()[0]).unwrap()],"route":{"final":"local"}});
            let path=directory.join("client.json");fs::write(&path,client_config.to_string()).unwrap();validate(&executable,&["check","-c"],&path).unwrap();
            let client=spawn(&executable,&["run","-c"],&path).unwrap();
            let deadline=Instant::now()+Duration::from_secs(5);
            while TcpStream::connect(("127.0.0.1",client_port)).is_err(){assert!(Instant::now()<deadline);thread::sleep(Duration::from_millis(20));}
            let agent=ureq::Agent::new_with_config(ureq::config::Config::builder().proxy(Some(ureq::Proxy::new(&format!("http://127.0.0.1:{client_port}")).unwrap())).max_idle_connections(0).timeout_global(Some(Duration::from_secs(5))).build());
            let target=format!("http://target.invalid:{target_port}/");
            let mut response=agent.get(&target).call().unwrap();assert_eq!(response.body_mut().read_to_string().unwrap(),"transport-ok");
            drop(server);
            assert!(agent.get(&target).config().timeout_global(Some(Duration::from_secs(2))).build().call().is_err(),"{kind}: traffic bypassed the selected server");
            drop(client);stopped.store(true,Ordering::Release);responder.join().unwrap();
            assert_eq!(directory.parent(),Some(root.as_path()));fs::remove_dir_all(directory).unwrap();
            println!("{kind}: actual request passed; stopped-server negative control passed");
        }
    }
}

#[cfg(test)]
mod repeated_audit_resource_tests {
    use super::*;
    #[test]
    fn resource_reason_survives_core_exit_and_nested_io_wrappers() {
        let fault=CoreFailure{message:"core exit".into(),resource:Some(io::Error::from_raw_os_error(10055))};
        assert!(socket_exhausted(&fault));let wrapped=io::Error::other(fault);assert!(socket_exhausted(&wrapped));
        let ordinary=CoreFailure{message:"invalid profile".into(),resource:None};assert!(!socket_exhausted(&ordinary));
    }
}

#[cfg(test)]
mod repeated_audit_wireguard_addresses {
    use super::*;
    #[test]
    fn host_addresses_and_clash_strings_receive_the_correct_host_prefix() {
        assert_eq!(wireguard_addresses(&json!({"ip":["10.0.0.2","fd00::2"]})).unwrap(),vec!["10.0.0.2/32","fd00::2/128"]);
        assert_eq!(wireguard_addresses(&json!({"ip":"10.0.0.2","ipv6":"fd00::2"})).unwrap(),vec!["10.0.0.2/32","fd00::2/128"]);
        assert!(wireguard_addresses(&json!({"ip":["10.0.0.2/128"]})).is_err());
    }
}

#[cfg(test)]
mod repeated_audit_wireguard_transport {
    use super::*;
    use std::{io::Write,net::UdpSocket};
    #[test]
    #[ignore]
    fn wireguard_carries_a_local_request_and_cannot_bypass_a_stopped_peer() {
        let root=PathBuf::from(std::env::var_os("ATLAS_CHECK_BACKEND").expect("isolated backend"));let executable=root.join("ThirdPartySource/Engine/sing-box.exe");
        let pair=||{let output=Command::new(&executable).args(["generate","wg-keypair"]).creation_flags(NO_WINDOW).output().unwrap();assert!(output.status.success());
            let output=String::from_utf8(output.stdout).unwrap();let find=|field:&str|output.lines().find_map(|line|line.split_once(':').filter(|(key,_)|key.trim().eq_ignore_ascii_case(field)).map(|(_,value)|value.trim().to_owned())).unwrap();(find("PrivateKey"),find("PublicKey"))};
        let (server_private,server_public)=pair();let(client_private,client_public)=pair();
        let directory=root.join(format!("wg-local-{}",&random_token().unwrap()[..10]));fs::create_dir(&directory).unwrap();
        let target=TcpListener::bind("127.0.0.1:0").unwrap();target.set_nonblocking(true).unwrap();let target_port=target.local_addr().unwrap().port();
        let stop=Arc::new(AtomicBool::new(false));let stopped=stop.clone();let responder=thread::spawn(move||{while !stopped.load(Ordering::Acquire){
            if let Ok((mut stream,_))=target.accept(){let _=stream.set_read_timeout(Some(Duration::from_secs(2)));let mut buffer=[0;2048];let _=stream.read(&mut buffer);
                let _=stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\ntransport-ok");}else{thread::sleep(Duration::from_millis(10));}
        }});
        let reserved=UdpSocket::bind("127.0.0.1:0").unwrap();let server_port=reserved.local_addr().unwrap().port();drop(reserved);
        let server_config=json!({"log":{"level":"error"},"endpoints":[{"type":"wireguard","tag":"wg-server","system":false,"address":["10.99.0.1/30"],"private_key":server_private,"listen_port":server_port,
            "peers":[{"public_key":client_public,"allowed_ips":["10.99.0.2/32"]}]}],"outbounds":[{"type":"direct","tag":"direct"}],
            "route":{"rules":[{"inbound":["wg-server"],"action":"route","outbound":"direct","override_address":"127.0.0.1","override_port":target_port}],"final":"direct"}});
        let path=directory.join("server.json");fs::write(&path,server_config.to_string()).unwrap();validate(&executable,&["check","-c"],&path).unwrap();let server=spawn(&executable,&["run","-c"],&path).unwrap();
        let encoded=|value:&str|url::form_urlencoded::byte_serialize(value.as_bytes()).collect::<String>();
        let profile=Profile::parse(&format!("wg://{}@127.0.0.1:{server_port}?publickey={}&address=10.99.0.2%2F30#local",encoded(&client_private),encoded(&server_public))).unwrap();
        let reserved=bind_port().unwrap();let client_port=port(&reserved).unwrap();drop(reserved);
        let client_config=json!({"log":{"level":"error"},"inbounds":[{"type":"http","listen":"127.0.0.1","listen_port":client_port}],"endpoints":[sing_proxy(profile.servers()[0]).unwrap()],"route":{"final":"local"}});
        let path=directory.join("client.json");fs::write(&path,client_config.to_string()).unwrap();validate(&executable,&["check","-c"],&path).unwrap();let client=spawn(&executable,&["run","-c"],&path).unwrap();
        let deadline=Instant::now()+Duration::from_secs(5);while TcpStream::connect(("127.0.0.1",client_port)).is_err(){assert!(Instant::now()<deadline);thread::sleep(Duration::from_millis(20));}
        let agent=ureq::Agent::new_with_config(ureq::config::Config::builder().proxy(Some(ureq::Proxy::new(&format!("http://127.0.0.1:{client_port}")).unwrap())).max_idle_connections(0).timeout_global(Some(Duration::from_secs(8))).build());
        let mut response=agent.get("http://192.0.2.123/").call().unwrap();assert_eq!(response.body_mut().read_to_string().unwrap(),"transport-ok");drop(server);
        assert!(agent.get("http://192.0.2.123/").config().timeout_global(Some(Duration::from_secs(2))).build().call().is_err(),"WireGuard was bypassed");
        drop(client);stop.store(true,Ordering::Release);responder.join().unwrap();assert_eq!(directory.parent(),Some(root.as_path()));fs::remove_dir_all(directory).unwrap();
        println!("WireGuard: request through local peer passed; stopped-peer negative control passed");
    }
}

#[cfg(test)]
mod clash_tun_import_tests {
    use super::*;
    use std::io::Read;
    #[test]
    #[ignore]
    fn legacy_clash_profile_retains_exclusions_after_real_import_and_core_validation() {
        let root=PathBuf::from(std::env::var_os("ATLAS_CHECK_BACKEND").expect("isolated backend"));let mut input=String::new();
        io::stdin().take(super::super::profile::MAX_PROFILE as u64+1).read_to_string(&mut input).unwrap();let profile=Profile::parse(&input).unwrap();
        let expected=profile.data["tun"]["route-exclude-address"].clone();assert!(!expected.as_array().unwrap().is_empty());
        let selected=text(&profile.servers()[0],"name").to_owned();
        for full in [false,true] {
            let session=Session::prepare(&root,&profile,&selected,true,full,Purpose::CheckAll,super::super::physical_uplink()).unwrap();
            let value:Value=serde_json::from_slice(&fs::read(session.directory.join("sing-box.json")).unwrap()).unwrap();let tun=list(&value,"inbounds").iter().find(|row|row["tag"]=="atlas-tun").unwrap();
            assert_eq!(tun["route_exclude_address"],expected);
        }
        Session::validate_tunnel(&root,&profile).unwrap();println!("Imported {} servers; preserved {} TUN exclusions in both routing modes; no system TUN started",profile.servers().len(),expected.as_array().unwrap().len());
    }
}
