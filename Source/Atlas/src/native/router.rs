use super::{Result, error_message, problem, random_token, socket_exhausted, storage};
use super::endpoint_probe::{Endpoint, Method};
use super::profile::{Profile, list, text};
use super::runtime::{Controller, ProbeUnavailable, Session};
use super::{processes, speed, startup, update::Update};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    fs,
    net::{Ipv6Addr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const THEME: &str = "Тёмная морфоцитная";
const THEMES: [&str; 9] = [THEME,"Светлая морфоцитная","Аврора","Космический градиент",
    "Графит","Океан","Аметист","Закат","Тёплый свет"];
const SOCKET_RETRY: Duration = Duration::from_secs(30);
const PING_RETRY_DELAY: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Measurements {
    method: Method,
    latest: HashMap<String, PingResult>,
    last_success: HashMap<String, (i64, Method)>,
    issue: String,
    retry_after: Option<Instant>,
    active: BTreeSet<String>,
}

struct PingActivity<'a> {
    measured: &'a Mutex<Measurements>,
    name: &'a str,
}

impl<'a> PingActivity<'a> {
    fn start(measured: &'a Mutex<Measurements>, name: &'a str) -> Self {
        measured.lock().expect("ping state").active.insert(name.to_owned());
        Self { measured, name }
    }
}

impl Drop for PingActivity<'_> {
    fn drop(&mut self) { self.measured.lock().expect("ping state").active.remove(self.name); }
}

struct SubscriptionRefresh {
    source_id: String,
    protected: String,
    task: JoinHandle<Result<(Profile, Value, Vec<Value>)>>,
}

#[derive(Clone, Copy)]
enum PingResult {
    Measured(i64),
    Address(i64, Method),
    AddressNoResponse(Method),
    NoResponse,
    Error,
    Skipped(&'static str),
}

struct PingBatch {
    cancelled: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

#[derive(Default)]
struct OnlineStats {
    receive: u64,
    send: u64,
    health: Option<Option<i64>>,
}

impl PingBatch {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.task.thread().unpark();
    }

    fn wait(self) {
        self.cancel();
        let _ = self.task.join();
    }
}

fn wait_for_ping(stop: &AtomicBool, delay: Duration) -> bool {
    let deadline = Instant::now() + delay;
    while !stop.load(Ordering::Acquire) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() { return true; }
        thread::park_timeout(left);
    }
    false
}

#[cfg(test)]
fn retry_ping<T>(stop: &AtomicBool, delay: Duration, mut check: impl FnMut() -> Result<T>) -> Result<T> {
    let result = check();
    if result.as_ref().is_err_and(|error| socket_exhausted(error.as_ref())) && wait_for_ping(stop, delay) {
        return check();
    }
    result
}

fn ping_batch<'a>(names: impl Iterator<Item = &'a str>, method: Method, width: usize, stop: &AtomicBool,
    measured: &Mutex<Measurements>, check: impl Fn(&str) -> Result<PingResult> + Sync) {
    let pending = Mutex::new(names.collect::<VecDeque<_>>());
    let limited = AtomicBool::new(false);
    let retries = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..width {
            scope.spawn(|| loop {
                if stop.load(Ordering::Acquire) || limited.load(Ordering::Acquire) { break; }
                let Some(name) = pending.lock().expect("ping queue").pop_front() else { break; };
                let result = { let _activity = PingActivity::start(measured, name); check(name) };
                if stop.load(Ordering::Acquire) { break; }
                if result.as_ref().is_err_and(|error| socket_exhausted(error.as_ref())) {
                    limited.store(true, Ordering::Release);
                    retries.lock().expect("ping retries").push(name);
                    break;
                }
                measured.lock().expect("ping state").complete(name, method, result);
            });
        }
    });
    if limited.load(Ordering::Acquire) && wait_for_ping(stop, PING_RETRY_DELAY) {
        let retries = retries.into_inner().expect("ping retries");
        for name in retries.into_iter().chain(pending.into_inner().expect("ping queue")) {
            if stop.load(Ordering::Acquire) { break; }
            let result = { let _activity = PingActivity::start(measured, name); check(name) };
            if stop.load(Ordering::Acquire) || !measured.lock().expect("ping state").complete(name, method, result) { break; }
        }
    }
}

fn ping_endpoints<'a>(targets: impl Iterator<Item = &'a (String,Option<Endpoint>)>, method: Method,
    interface: Option<u32>, stop: &AtomicBool, measured: &Mutex<Measurements>) {
    let mut endpoints = HashMap::new();
    let mut aliases: HashMap<_,Vec<_>> = HashMap::new();
    for (name,endpoint) in targets {
        let result = if let Some(endpoint) = endpoint {
            let actual = if method == Method::Auto { endpoint.quick_method() } else { method };
            if let Some(reason) = endpoint.unsupported(actual) { Some(PingResult::Skipped(reason)) }
            else {
                aliases.entry(endpoint.probe_key(actual)).or_default().push(name.as_str());
                endpoints.insert(name.as_str(),(endpoint,actual));
                None
            }
        } else { Some(PingResult::Skipped("У профиля нет одного адреса для прямой проверки.")) };
        if let Some(result) = result { measured.lock().expect("ping state").record(name,method,result); }
    }
    ping_batch(aliases.values().map(|names| names[0]),method,4,stop,measured,|name| {
        let (endpoint,actual) = endpoints[name];
        endpoint.measure(actual,interface,stop).map(|delay| delay.map_or(PingResult::AddressNoResponse(actual),|delay| PingResult::Address(delay,actual)))
    });
    let mut state = measured.lock().expect("ping state");
    for names in aliases.values() {
        if let Some(result) = state.latest.get(names[0]).copied() {
            for name in names.iter().skip(1) { state.record(name,method,result); }
        }
    }
}

impl Measurements {
    fn record(&mut self, name: &str, method: Method, result: PingResult) {
        if let PingResult::Measured(delay) = result {
            self.last_success.insert(name.to_owned(), (delay, if method == Method::Auto { Method::Vpn } else { method }));
        }
        if let PingResult::Address(delay,actual) = result {
            self.last_success.insert(name.to_owned(),(delay,actual));
        }
        if method == self.method {
            self.latest.insert(name.to_owned(), result);
        }
    }

    fn record_issue(&mut self, error: &(dyn std::error::Error + 'static)) {
        self.issue = error_message(error);
        if socket_exhausted(error) { self.retry_after = Some(Instant::now() + SOCKET_RETRY); }
    }

    fn complete(&mut self, name: &str, method: Method, result: Result<PingResult>) -> bool {
        let measurement = match result {
            Ok(result) => result,
            Err(error) if error.is::<ProbeUnavailable>() => PingResult::NoResponse,
            Err(error) if socket_exhausted(error.as_ref()) => {
                self.record_issue(error.as_ref());
                return false;
            }
            Err(_) => {
                self.issue = "Не удалось завершить часть локальных замеров.".to_owned();
                PingResult::Error
            }
        };
        self.record(name, method, measurement);
        true
    }
}

pub(crate) struct Router {
    root: PathBuf,
    window: isize,
    settings: Value,
    launch_at_sign_in: bool,
    path: PathBuf,
    profile: Option<Profile>,
    servers: Vec<Value>,
    draft: Option<Profile>,
    session: Option<Session>,
    selected: String,
    ping: Option<PingBatch>,
    speed: Option<speed::Test>,
    measured: Arc<Mutex<Measurements>>,
    issue: String,
    stats: Arc<Mutex<OnlineStats>>,
    monitor: Option<(Arc<AtomicBool>, thread::Thread)>,
    logs: VecDeque<String>,
    journal: super::journal::Journal,
    update: Update,
    subscription_refresh: Option<SubscriptionRefresh>,
    subscription_attempts: HashMap<String, Instant>,
    recovery: super::recovery::Recovery,
    network: super::recovery::NetworkWatch,
    next_maintenance: Instant,
    recent_core_errors: Vec<Value>,
}

impl Router {
    pub(crate) fn load(root: PathBuf, window: isize) -> Self {
        let mut settings=storage::load(&root);
        if settings.get("NativeSubscription").is_none() {
            let path=storage::resolve(&root,text(&settings,"ConfigPath"));
            if let Some(source)=settings["ProfileSubscriptions"].as_object().and_then(|sources|sources.iter()
                .find(|(key,_)|normalized(&storage::resolve(&root,key))==normalized(&path)).map(|(_,value)|value.clone())) {
                settings["NativeSubscription"]=source;
            }
        }
        let settings = super::sources::snapshot(&settings).unwrap_or(settings);
        let path = match settings.get("ConfigPath") {
            Some(Value::Null) => PathBuf::new(),
            _ => storage::resolve(&root, settings["ConfigPath"].as_str().unwrap_or("Profiles/default.yaml")),
        };
        let (profile,issue) = match Profile::load(&path) {
            Ok(profile) => (Some(profile),String::new()),
            Err(error) if settings["ConfigPath"].is_string() => (None,format!("Не удалось прочитать сохранённый профиль. {}",error_message(error.as_ref()))),
            Err(_) => (None,String::new()),
        };
        let servers: Vec<_> = profile.iter().flat_map(Profile::servers).map(describe).collect();
        let mut update = Update::load(&root);
        if settings["AutoCheckUpdates"] == true && update.message().is_empty() { update.check(); }
        let selected = settings["NativeSelected"].as_str()
            .or_else(|| settings["ProfileSelections"].get(path.to_string_lossy().as_ref()).and_then(Value::as_str))
            .filter(|name| servers.iter().any(|node| text(node, "name") == *name))
            .or_else(|| servers.first().map(|node| text(node, "name")))
            .unwrap_or_default().to_owned();
        Self {
            root, window, settings, launch_at_sign_in: startup::enabled().unwrap_or(false),
            path, profile, servers, draft: None, session: None, selected, ping: None, speed: None,
            measured: Arc::new(Mutex::new(Measurements::default())), issue,
            stats: Arc::new(Mutex::new(OnlineStats::default())), monitor:None,
            journal: Default::default(),
            logs: VecDeque::from(["Запущен самостоятельный модуль Rust.".to_owned()]),
            update, subscription_refresh: None, subscription_attempts:HashMap::new(),
            recovery:Default::default(), network:super::recovery::NetworkWatch::new(),
            next_maintenance:Instant::now(), recent_core_errors:Vec::new(),
        }
    }

    pub(crate) fn auto_connect(&self, windows_logon: bool) -> bool {
        !self.selected.is_empty() && self.settings[if windows_logon { "AutoConnectOnStartup" } else { "AutoConnectOnOpen" }] == true
    }

    pub(crate) fn connect_on_startup(&mut self) {
        if let Err(error)=self.connect(){if self.issue.is_empty(){self.issue=error_message(error.as_ref());}}
    }

    pub(crate) fn refresh_on_startup(&mut self) {
        let source = self.settings["NativeSourceId"].as_str().unwrap_or_default().to_owned();
        self.start_refresh(&source);
    }

    fn start_refresh(&mut self, source_id: &str) {
        if self.subscription_refresh.is_some() { return; }
        let Ok(settings) = super::sources::snapshot(&self.settings) else { return; };
        let Some(source) = list(&settings,"NativeSources").iter().find(|entry| text(entry,"id") == source_id) else { return; };
        let Some(protected) = source["NativeSubscription"]["ProtectedUrl"].as_str() else { return; };
        let protected = protected.to_owned();
        self.subscription_attempts.insert(source_id.to_owned(),Instant::now());
        let url=match storage::read_url(&protected) {
            Ok(url)=>url,
            Err(_)=>{let message="Сохранённая ссылка подписки недоступна. Добавь ссылку заново; рабочий профиль сохранён.";
                if self.settings["NativeSourceId"]==source_id{self.issue=message.into();}self.log(message);return;}
        };
        let metadata = source["NativeSubscription"]["Metadata"].clone();
        let root = self.root.clone();
        let path = storage::resolve(&root, text(source, "ConfigPath"));
        self.subscription_refresh = Some(SubscriptionRefresh { source_id:source_id.to_owned(), protected,
            task: thread::spawn(move || {
                let previous = Profile::load(&path).ok();
                let mut checked = Vec::new();
                let (profile, metadata) = storage::download_cached(&root, &url, &metadata, |profile| {
                    // Validate the final rules on this worker. Keep the provider's
                    // original list so concurrent user edits (including removals)
                    // can be replayed against it without resurrecting old rules.
                    let original = list(&profile.data, "rules").to_vec();
                    merge_user_rules(profile, previous.as_ref());
                    let result = Session::validate_tunnel(&root, profile);
                    checked = list(&profile.data, "rules").to_vec();
                    profile.set_rules(&original);
                    result
                })?;
                Ok((profile, metadata, checked))
            }) });
    }

    fn collect_subscription(&mut self) {
        if !self.subscription_refresh.as_ref().is_some_and(|job| job.task.is_finished())
            || self.draft.is_some() || self.speed.as_ref().is_some_and(speed::Test::running)
            || self.ping.as_ref().is_some_and(|batch| !batch.task.is_finished()) { return; }
        let job = self.subscription_refresh.take().expect("finished subscription refresh");
        let Ok(settings) = super::sources::snapshot(&self.settings) else { return; };
        let Some(target) = list(&settings,"NativeSources").iter().find(|entry| text(entry,"id")==job.source_id
            && entry["NativeSubscription"]["ProtectedUrl"].as_str()==Some(job.protected.as_str())).cloned() else { return; };
        let active = self.settings["NativeSourceId"] == job.source_id;
        let result = job.task.join().unwrap_or_else(|_| Err(problem("Обновление подписки прервано.")))
            .and_then(|(mut profile, mut metadata, checked)| {
                let inactive = if active { None } else {
                    Profile::load(&storage::resolve(&self.root,text(&target,"ConfigPath"))).ok()
                };
                merge_user_rules(&mut profile, if active { self.profile.as_ref() } else { inactive.as_ref() });
                if list(&profile.data, "rules") != checked {
                    Session::validate_tunnel(&self.root, &profile)?;
                }
                let protected = metadata.as_object_mut().and_then(|object|object.remove("ProtectedUpdateUrl"))
                    .and_then(|value|value.as_str().map(str::to_owned)).unwrap_or(job.protected);
                if active {self.set_profile_for(profile,Some((protected,metadata)),true,Some(target))}
                else {self.cache_subscription(profile,protected,metadata,target)}
            });
        match result {
            Ok(()) => self.log("Подписка обновлена. Пользовательские маршруты сохранены."),
            Err(error) => {
                let message = format!("Не удалось обновить подписку. Рабочий профиль сохранён. {}",error_message(error.as_ref()));
                self.log(&message);
                if active && self.issue.is_empty() {self.issue=message;}
            }
        }
    }

    fn cache_subscription(&mut self, profile:Profile, protected:String, metadata:Value, mut target:Value) -> Result<()> {
        let old = storage::resolve(&self.root,text(&target,"ConfigPath"));
        let changed=!old.starts_with(&self.root)||Profile::load(&old).map_or(true,|previous|previous.data!=profile.data);
        let path=if changed {self.root.join("Profiles").join(format!("native-{}.yaml",&random_token()?[..12]))}else{old.clone()};
        if changed {
            let bytes=serde_yaml_ng::to_string(&profile.data)?;
            if bytes.len()>super::profile::MAX_PROFILE{return Err(problem("Профиль превышает допустимый размер."));}
            storage::save_file(&path,bytes.as_bytes())?;
        }
        let mut settings=super::sources::snapshot(&self.settings)?;
        target["ConfigPath"]=json!(path.strip_prefix(&self.root)?.to_string_lossy());
        target["NativeSubscription"]=json!({"ProtectedUrl":protected,"Metadata":metadata});
        if let Some(entry)=settings["NativeSources"].as_array_mut().and_then(|entries|entries.iter_mut().find(|e|e["id"]==target["id"])) {*entry=target;}
        else {if changed{let _=fs::remove_file(path);}return Ok(());}
        if let Err(error)=storage::save_file(&self.root.join("native-settings.json"),&serde_json::to_vec_pretty(&settings)?) {
            if changed{let _=fs::remove_file(path);}return Err(error);
        }
        self.settings=settings;
        self.discard_unused_cache(&old);
        Ok(())
    }

    pub(crate) fn maintain(&mut self) {
        let now=Instant::now();
        if now<self.next_maintenance {return;}
        self.next_maintenance=now+Duration::from_secs(1);
        self.collect_subscription();
        let online=self.connection_running();
        if online {self.recovery.stable(now);}
        if self.network.changed(now) && self.recovery.wanted {
            self.stop_session();self.recovery.manual(true);self.recovery.schedule(now);
            self.issue="Сеть изменилась. Восстанавливаем VPN…".into();self.log("Изменение сети: запланировано восстановление VPN.");
        }
        if self.recovery.ready(now) {
            if let Some(batch)=self.ping.take(){batch.wait();}
            let result=self.profile.as_ref().ok_or_else(||problem("Профиль VPN отсутствует."))
                .and_then(|profile|self.start_session(profile,&self.selected));
            match result {
                Ok(session)=>{self.install_session(session);self.log("Подключение VPN восстановлено.");}
                Err(error)=>self.connection_failed(error.as_ref(),Instant::now()),
            }
        }
        if self.subscription_refresh.is_none() {
            let now_ms=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
            let due=list(&self.settings,"NativeSources").iter().find(|entry| {
                let id=text(entry,"id");
                entry["NativeSubscription"]["ProtectedUrl"].is_string()
                    && self.subscription_attempts.get(id).is_none_or(|last|last.elapsed()>=Duration::from_secs(900))
                    && subscription_due(&entry["NativeSubscription"]["Metadata"],now_ms)
            }).map(|entry|text(entry,"id").to_owned());
            if let Some(id)=due {self.start_refresh(&id);}
        }
    }

    fn log(&mut self, message: &str) {
        if self.logs.len() >= 80 { self.logs.pop_front(); }
        self.logs.push_back(message.to_owned());
    }

    fn save(&self) -> Result<()> {
        storage::save_file(&self.root.join("native-settings.json"), &serde_json::to_vec_pretty(&super::sources::snapshot(&self.settings)?)?)
    }

    fn save_preferences(&mut self, request: &Value) -> Result<()> {
        let launch = request["launchAtSignIn"] == true;
        let mut updated = self.settings.clone();
        updated["InterfaceScale"] = json!(request["scale"].as_f64().unwrap_or(1.0).clamp(0.8, 1.5));
        updated["AutoConnectOnStartup"] = json!(launch && request["connectAtSignIn"] == true);
        updated["AutoConnectOnOpen"] = json!(request["connectOnOpen"] == true);
        updated["AutoCheckUpdates"] = json!(request["automaticUpdates"] == true);
        if let Some(enabled) = request["animationsEnabled"].as_bool() {
            updated["AnimationsEnabled"] = json!(enabled);
        }
        let updated=super::sources::snapshot(&updated)?;
        storage::save_file(&self.root.join("native-settings.json"), &serde_json::to_vec_pretty(&updated)?)?;
        if launch != self.launch_at_sign_in && let Err(error) = startup::set_enabled(launch) {
            self.save()?;
            return Err(problem(format!("Планировщик Windows не принял изменение автозапуска. {error}")));
        }
        self.launch_at_sign_in = launch;
        self.settings = updated;
        Ok(())
    }

    fn connection_failed(&mut self,error:&(dyn std::error::Error+'static),now:Instant) {
        if socket_exhausted(error){self.recovery.resource_backoff(now);}else{self.recovery.schedule(now);}
        self.issue=error_message(error);
        if self.recovery.exhausted(){self.issue.push_str(" Автовосстановление остановлено после четырёх попыток. Нажми подключение для повтора.");}
        let message=self.issue.clone();self.log(&message);
    }

    fn can_tun() -> bool {
        unsafe { windows::Win32::UI::Shell::IsUserAnAdmin().as_bool() }
    }

    fn connect(&mut self) -> Result<()> {
        if let Some(batch) = self.ping.take() { batch.wait(); }
        let profile = self.profile.as_ref().ok_or_else(|| problem("Выбери профиль VPN."))?;
        let retry_allowed=Self::can_tun()&&!super::tunnel_in_use()&&!self.selected.is_empty();
        self.recovery.manual(retry_allowed);
        match self.start_session(profile,&self.selected) {
            Ok(session)=>{self.install_session(session);Ok(())}
            Err(error)=>{self.connection_failed(error.as_ref(),Instant::now());Err(error)}
        }
    }

    fn start_session(&self, profile: &Profile, selected: &str) -> Result<Session> {
        if !Self::can_tun() { return Err(problem("Для запуска TUN нужны права администратора Windows.")); }
        if selected.is_empty() { return Err(problem("Добавь подписку или выбери профиль VPN.")); }
        if super::tunnel_in_use() { return Err(problem("MorphocyteTUN уже используется. Останови VPN в другой копии Морфоцита.")); }
        let full_tunnel = self.settings["FullTunnel"] == true;
        // Retry timing belongs to Recovery; do not allocate another core after
        // only one second when Windows has already reported socket exhaustion.
        Session::start(&self.root,profile,selected,true,full_tunnel)
    }

    fn install_session(&mut self, session: Session) {
        self.start_monitor(session.controller());
        self.session = Some(session);
        self.recovery.wanted=true;
        self.recovery.connected(Instant::now());
        self.issue.clear();
        self.log("Ядро sing-box запущено напрямую из Морфоцита.");
    }

    fn disconnect(&mut self) {
        self.recovery.manual(false);
        self.stop_session();
    }

    fn stop_session(&mut self) {
        self.journal = Default::default();
        if let Some(test) = self.speed.take() { test.cancel(); }
        self.stop_monitor();
        let batch = self.ping.take();
        if let Some(batch) = &batch { batch.cancel(); }
        if self.session.take().is_some() { self.log("VPN остановлен."); }
        if let Some(batch) = batch { batch.wait(); }
    }

    fn stop_monitor(&mut self) {
        if let Some((cancel, worker)) = self.monitor.take() {
            cancel.store(true, Ordering::Release);
            worker.unpark();
        }
        self.stats = Arc::new(Mutex::new(OnlineStats::default()));
    }

    fn start_monitor(&mut self, controller: Controller) {
        self.stop_monitor();
        let stop = Arc::new(AtomicBool::new(false));
        let data = Arc::clone(&self.stats);
        let traffic_stop = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            let mut retry = Duration::from_secs(1);
            while !traffic_stop.load(Ordering::Acquire) {
                let result = controller.stream_traffic(&traffic_stop, |receive, send| {
                    retry = Duration::from_secs(1);
                    let mut stats = data.lock().expect("online statistics");
                    stats.receive = receive;
                    stats.send = send;
                });
                if traffic_stop.load(Ordering::Acquire) { break; }
                {
                    let mut stats = data.lock().expect("online statistics");
                    stats.receive = 0;
                    stats.send = 0;
                }
                let delay = if result.as_ref().is_err_and(|error| socket_exhausted(error.as_ref())) {
                    SOCKET_RETRY
                } else {
                    retry
                };
                thread::park_timeout(delay);
                retry = (delay * 2).min(SOCKET_RETRY);
            }
        });
        self.monitor = Some((stop, worker.thread().clone()));
    }

    fn ping_start(&mut self, method: Method) -> Result<()> {
        if self.speed.as_ref().is_some_and(speed::Test::running) { return Ok(()); }
        if self.ping.as_ref().is_some_and(|batch| !batch.task.is_finished()) { return Ok(()); }
        if let Some(batch) = self.ping.take() { batch.wait(); }
        if self.measured.lock().expect("ping state").retry_after.is_some_and(|until| Instant::now() < until) { return Ok(()); }
        let Some(profile) = self.profile.clone() else { return Ok(()); };
        let targets = profile.servers().into_iter().map(|node| {
            (text(node,"name").to_owned(), (method != Method::Vpn).then(|| Endpoint::from_node(node)).flatten())
        }).collect::<Vec<_>>();
        if targets.is_empty() { return Ok(()); }
        let loopback_fixture = cfg!(feature = "isolated-check")
            && targets.iter().filter_map(|(_, endpoint)| endpoint.as_ref()).all(Endpoint::is_loopback);
        let tunnel_active = self.session.is_some() || (!loopback_fixture && super::tunnel_in_use());
        let interface = super::physical_uplink().and_then(|name| super::adapters().into_iter().find(|row| row.name == name).map(|row| row.index));
        if matches!(method,Method::Tcp|Method::Icmp) && tunnel_active && interface.is_none() {
            return Err(problem("Останови VPN Морфоцита перед проверкой адресов напрямую."));
        }
        let active = self.session.as_ref().and_then(|session| session.prober().ok());
        let uplink = self.session.as_ref().and_then(Session::uplink).map(str::to_owned)
            .or_else(|| if tunnel_active && matches!(method,Method::Vpn|Method::Auto) { super::physical_uplink() } else { None });
        let root = self.root.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&cancelled);
        let measured = Arc::clone(&self.measured);
        {
            let mut state = measured.lock().expect("ping state");
            if state.method != method { state.latest.clear(); }
            state.method = method;
            state.issue.clear();
            state.retry_after = None;
        }
        let task = thread::spawn(move || {
            if stop.load(Ordering::Acquire) { return; }
            if method == Method::Auto && (!tunnel_active || interface.is_some()) {
                ping_endpoints(targets.iter().filter(|(_,endpoint)| endpoint.is_some()),method,interface,&stop,&measured);
                if stop.load(Ordering::Acquire) || measured.lock().expect("ping state").retry_after.is_some() { return; }
            }
            if matches!(method,Method::Vpn|Method::Auto) {
                let targets = targets.iter().filter(|(_,endpoint)| method == Method::Vpn || endpoint.is_none() || (tunnel_active && interface.is_none())).collect::<Vec<_>>();
                if targets.is_empty() { return; }
                let nodes: HashMap<_, _> = profile.servers().into_iter().map(|node| (text(node, "name"), node)).collect();
                let available = |name: &str| active.as_ref().filter(|probe| probe.contains(name));
                let can_launch = !tunnel_active || uplink.is_some();
                // All profiles share the coordinator. Full provider Xray configs
                // are started lazily, bounded by the measurement worker count.
                let temporary = targets.iter().filter(|(name, _)| can_launch && available(name).is_none())
                    .filter_map(|(name, _)| nodes.get(name.as_str()).copied())
                    .collect::<Vec<_>>();
                let shared = if temporary.len() > 1 {
                    match Session::start_probe(&root, &profile, &temporary, uplink.as_deref()) {
                        Ok(session) => Some(session),
                        Err(error) if socket_exhausted(error.as_ref()) => {
                            measured.lock().expect("ping state").record_issue(error.as_ref());
                            return;
                        }
                        // Test profiles independently if one prevented the shared start.
                        Err(_) => None,
                    }
                } else { None };
                let shared_probe = shared.as_ref().and_then(|session| session.prober().ok());
                ping_batch(targets.iter().map(|(name, _)| name.as_str()), method, 4, &stop, &measured, |name| {
                    if let Some(probe) = available(name).or_else(|| shared_probe.as_ref().filter(|probe| probe.contains(name))) {
                        return probe.latency(name, Some(&stop)).map(PingResult::Measured);
                    }
                    if !can_launch {
                        return Ok(PingResult::Skipped("Для проверки других серверов останови VPN. Сетевой интерфейс не определён."));
                    }
                    let node = nodes.get(name).ok_or_else(|| problem("Профиль сервера не найден."))?;
                    let testing = Session::start_probe(&root, &profile, &[*node], uplink.as_deref())?;
                    testing.prober()?.latency(name, Some(&stop)).map(PingResult::Measured)
                });
                return;
            }
            ping_endpoints(targets.iter(),method,interface,&stop,&measured);
        });
        self.ping = Some(PingBatch { cancelled, task });
        Ok(())
    }

    fn set_profile(&mut self, profile: Profile, source: Option<(String, Value)>, validated: bool) -> Result<()> {
        self.set_profile_for(profile, source, validated, None)
    }

    fn set_profile_for(&mut self, profile: Profile, source: Option<(String, Value)>, validated: bool, target: Option<Value>) -> Result<()> {
        let nodes = profile.servers();
        let Some(first) = nodes.first() else { return Err(problem("В профиле отсутствуют VPN-серверы.")); };
        let changed = self.profile.as_ref().is_none_or(|previous| previous.data != profile.data);
        if changed {
            if let Some(batch) = self.ping.take() { batch.wait(); }
            if !validated { Session::validate_tunnel(&self.root, &profile)?; }
        }
        // A saved source is a location, not proof that its cached bytes match the
        // newly downloaded profile. Never commit new metadata with an old file.
        let candidate=target.as_ref().and_then(|value|value["ConfigPath"].as_str())
            .map(|path|storage::resolve(&self.root,path)).unwrap_or_else(||self.path.clone());
        let reusable=candidate.starts_with(self.root.join("Profiles"))
            && Profile::load(&candidate).is_ok_and(|cached|cached.data==profile.data);
        let write_profile=!reusable;
        let path=if reusable {candidate}else{self.root.join("Profiles").join(format!("native-{}.yaml",&random_token()?[..12]))};
        let mut settings = super::sources::snapshot(&self.settings)?;
        let destination = target.or_else(|| source.as_ref().and_then(|(secret,_)| storage::read_url(secret).ok())
            .and_then(|url| super::sources::find_url(&settings,&url)));
        let obsolete=destination.as_ref().and_then(|v|v["ConfigPath"].as_str()).map(|p|storage::resolve(&self.root,p));
        let previous_choice = destination.as_ref().and_then(|v| v["NativeSelected"].as_str()).unwrap_or(&self.selected);
        let chosen = nodes.iter().find(|node| text(node, "name") == previous_choice)
            .map(|node| text(node, "name")).unwrap_or_else(|| text(first, "name")).to_owned();
        let updated = source.as_ref().map(|(secret, metadata)| json!({"ProtectedUrl":secret,"Metadata":metadata}));
        let new_id = match destination.as_ref().and_then(|v|v["id"].as_str()) {
            Some(id) => id.to_owned(),
            None if source.is_none() => settings["NativeSourceId"].as_str().unwrap_or_default().to_owned(),
            None => random_token()?,
        };
        settings["NativeSourceId"] = json!(if new_id.is_empty() {random_token()?} else {new_id});
        if let Some(value) = destination {settings["FullTunnel"]=value["FullTunnel"].clone();}
        settings["NativeSelected"] = json!(chosen);
        settings["ConfigPath"] = json!(path.strip_prefix(&self.root)?.to_string_lossy());
        settings["NativeSubscription"] = updated.unwrap_or(Value::Null);
        let settings = super::sources::snapshot(&settings)?;
        let encoded_settings = serde_json::to_vec_pretty(&settings)?;
        if write_profile {
            let encoded=serde_yaml_ng::to_string(&profile.data)?;
            if encoded.len()>super::profile::MAX_PROFILE {return Err(problem("После преобразования профиль превышает 8 МБ. Уменьши его размер."));}
            storage::save_file(&path,encoded.as_bytes())?;
        }
        let reconnect = (changed || chosen != self.selected || settings["FullTunnel"] != self.settings["FullTunnel"]) && self.connection_running();
        let replacement: Result<Option<Session>> = (|| {
            let session = if reconnect {
                self.disconnect();
                let previous_mode=self.settings["FullTunnel"].clone();
                self.settings["FullTunnel"]=settings["FullTunnel"].clone();
                let result=self.start_session(&profile,&chosen);
                self.settings["FullTunnel"]=previous_mode;
                Some(result?)
            } else { None };
            storage::save_file(&self.root.join("native-settings.json"), &encoded_settings)?;
            Ok(session)
        })();
        let session = match replacement {
            Ok(session) => session,
            Err(error) => {
                if write_profile { let _ = fs::remove_file(&path); }
                if reconnect {
                    let message = match self.connect() {
                        Ok(()) => "Прежнее подключение восстановлено.".into(),
                        Err(restore) => {
                            self.issue = format!("Не удалось восстановить VPN. {}", error_message(restore.as_ref()));
                            self.issue.clone()
                        }
                    };
                    return Err(problem(format!("{} {message}", error_message(error.as_ref()))));
                }
                return Err(error);
            }
        };
        let previous_path=self.path.clone();
        self.settings = settings;
        self.path = path;
        // Only remove an obsolete managed file after committing the replacement,
        // and only if no saved source still uses it. User files are never removed.
        for old in [Some(previous_path),obsolete].into_iter().flatten() {
            self.discard_unused_cache(&old);
        }
        self.selected = chosen;
        if changed {
            self.servers = nodes.into_iter().map(describe).collect();
            self.profile = Some(profile);
            self.measured = Arc::new(Mutex::new(Measurements::default()));
        }
        self.draft = None;
        self.issue.clear();
        if let Some(session) = session { self.install_session(session); }
        self.log("Профиль VPN загружен.");
        Ok(())
    }

    fn discard_unused_cache(&self, old: &Path) {
        let folder = self.root.join("Profiles");
        let Some(id) = old.file_name().and_then(|f| f.to_str())
            .and_then(|f| f.strip_prefix("native-")).and_then(|f| f.strip_suffix(".yaml")) else { return };
        use std::os::windows::fs::MetadataExt;
        if old.parent() != Some(folder.as_path()) || id.len() != 12 || !id.bytes().all(|b| b.is_ascii_hexdigit())
            || !folder.symlink_metadata().is_ok_and(|m| m.is_dir() && m.file_attributes() & 0x400 == 0)
            || !old.symlink_metadata().is_ok_and(|m| m.is_file() && m.file_attributes() & 0x400 == 0) { return; }
        let Ok(real) = old.canonicalize() else { return };
        if !list(&self.settings,"NativeSources").iter().any(|e| {
            let path = storage::resolve(&self.root, text(e,"ConfigPath"));
            normalized(&path) == normalized(old) || path.canonicalize().is_ok_and(|p|normalized(&p)==normalized(&real))
        }) {
            let _ = fs::remove_file(old);
        }
    }

    fn remove_source(&mut self, id: &str) -> Result<()> {
        self.require_saved_routes()?;
        let mut settings = super::sources::snapshot(&self.settings)?;
        let current = settings["NativeSourceId"] == id;
        if current && (self.session.is_some() || self.recovery.pending()
            || self.ping.as_ref().is_some_and(|batch| !batch.task.is_finished())
            || self.speed.as_ref().is_some_and(speed::Test::running)) {
            return Err(problem("Профиль используется. Выбери другой профиль или заверши подключение и замеры."));
        }
        if self.subscription_refresh.as_ref().is_some_and(|job| job.source_id == id) {
            return Err(problem("Дождись завершения обновления этого профиля."));
        }
        let entries = settings["NativeSources"].as_array_mut().expect("source snapshot");
        let index = entries.iter().position(|row| !id.is_empty() && row["id"] == id)
            .ok_or_else(||problem("Сохранённый профиль не найден."))?;
        let removed = entries.remove(index);
        let old = storage::resolve(&self.root, text(&removed, "ConfigPath"));
        if !entries.iter().any(|entry| normalized(&storage::resolve(&self.root,text(entry,"ConfigPath"))) == normalized(&old)) {
            for field in ["ProfileSubscriptions","ProfileSelections"] {
                if let Some(map) = settings.get_mut(field).and_then(Value::as_object_mut) {
                    map.retain(|path,_| normalized(&storage::resolve(&self.root,path)) != normalized(&old));
                }
            }
        }
        if current {
            // Do not silently select a different provider on the next launch.
            for field in ["ConfigPath","NativeSourceId","NativeSubscription","NativeSelected"] {
                settings[field] = Value::Null;
            }
        }
        storage::save_file(&self.root.join("native-settings.json"), &serde_json::to_vec_pretty(&settings)?)?;
        self.settings = settings;
        self.subscription_attempts.remove(id);
        if current {
            self.disconnect();
            self.profile = None;
            self.path = PathBuf::new();
            self.servers.clear();
            self.selected.clear();
            self.measured = Arc::new(Mutex::new(Measurements::default()));
            self.issue.clear();
        }
        self.discard_unused_cache(&old);
        self.log("Сохранённый профиль удалён.");
        Ok(())
    }

    fn require_saved_routes(&self)->Result<()> {
        if self.draft.is_some() {return Err(problem("Сначала примени изменения маршрутов: они ещё не сохранены."));}Ok(())
    }

    fn source(&self) -> Option<&Value> {
        if let Some(value) = self.settings.get("NativeSubscription") { return (!value.is_null()).then_some(value); }
        self.settings["ProfileSubscriptions"].as_object()?.iter()
            .find(|(path, _)| normalized(&storage::resolve(&self.root, path)) == normalized(&self.path))
            .map(|(_, value)| value)
    }

    fn subscription_url(&self) -> Result<Option<String>> {
        self.source().and_then(|source| source["ProtectedUrl"].as_str())
            .map(|protected| storage::read_url(protected)
                .map_err(|_| problem("Сохранённая ссылка недоступна. Укажи её заново.")))
            .transpose()
    }

    fn download_profile(&mut self, source: &str) -> Result<()> {
        self.require_saved_routes()?;
        if self.subscription_refresh.is_some(){return Err(problem("Дождись завершения текущего обновления подписки."));}
        if let Some(batch) = self.ping.take() { batch.wait(); }
        let settings = super::sources::snapshot(&self.settings)?;
        let saved = super::sources::find_url(&settings,source);
        if let Some(id)=saved.as_ref().and_then(|entry|entry["id"].as_str()){self.subscription_attempts.insert(id.to_owned(),Instant::now());}
        let previous = saved.as_ref().and_then(|entry|entry["ConfigPath"].as_str())
            .and_then(|path|Profile::load(&storage::resolve(&self.root,path)).ok());
        let previous_metadata=saved.as_ref().map(|entry|entry["NativeSubscription"]["Metadata"].clone()).unwrap_or_default();
        let (profile, mut metadata) = storage::download_cached(&self.root, source, &previous_metadata, |profile| {
            merge_user_rules(profile, previous.as_ref());
            Session::validate_tunnel(&self.root, profile)
        })?;
        let protected=metadata.as_object_mut().and_then(|object|object.remove("ProtectedUpdateUrl"))
            .and_then(|value|value.as_str().map(str::to_owned)).map(Ok).unwrap_or_else(||storage::protect_url(source))?;
        self.set_profile_for(profile, Some((protected,metadata)), true, saved)
    }

    fn route_rules(&self) -> Vec<Value> {
        self.draft.as_ref().or(self.profile.as_ref()).map_or_else(Vec::new, |profile|
            list(&profile.data, "rules").iter().filter_map(|raw|editable(raw).map(|mut rule| {
                if list(&profile.data,"morphocyte-provider-rules").contains(raw) {rule["locked"]=json!(true);rule["folder"]=json!("Правила подписки");}
                rule
            })).collect())
    }

    fn set_connection_route(&mut self, request: &Value) -> Result<()> {
        let (kind, address) = connection_rule_target(text(request, "address"))
            .ok_or_else(|| problem("У соединения нет подходящего адреса для правила."))?;
        let target = text(request, "route");
        if !matches!(target, "VPN" | "DIRECT" | "REJECT") {
            return Err(problem("Неизвестный маршрут правила."));
        }
        let mut profile = self.draft.as_ref().or(self.profile.as_ref()).cloned()
            .ok_or_else(|| problem("Выбери YAML-профиль."))?;
        let mut rules = list(&profile.data, "rules").to_vec();
        let entry = json!(format!("{kind},{address},{target}"));
        if rules.first() == Some(&entry) { return Ok(()); }
        let existing = rules.iter().position(|raw| !list(&profile.data,"morphocyte-provider-rules").contains(raw) && editable(raw).is_some_and(|rule| {
            rule["kind"] == kind && text(&rule, "value").trim_end_matches('.').eq_ignore_ascii_case(&address)
        }));
        if let Some(index) = existing { rules.remove(index); }
        rules.insert(0, entry);
        profile.set_rules(&rules);
        self.draft = Some(profile);
        Ok(())
    }

    fn edit(&mut self, op: &str, request: &Value) -> Result<()> {
        let mut next = self.draft.as_ref().or(self.profile.as_ref()).cloned()
            .ok_or_else(|| problem("Выбери YAML-профиль."))?;
        let mut raw = list(&next.data, "rules").to_vec();
        let kind = text(request,"kind");
        let name = text(request,"value").trim();
        if name.is_empty() || name.contains(',') || name.chars().any(char::is_control)
            || !matches!(kind,"DOMAIN"|"DOMAIN-SUFFIX"|"DOMAIN-KEYWORD"|"PROCESS-NAME"|"PROCESS-PATH"|"IP-CIDR"|"IP-CIDR6"|"SRC-IP-CIDR"|"GEOSITE"|"GEOIP"|"DOMAIN-REGEX")
        {
            return Err(problem("Введите корректное правило маршрутизации."));
        }
        let target = text(request,"route");
        if matches!(op,"rule_add"|"rule_route") && !matches!(target,"VPN"|"DIRECT"|"REJECT") {
            return Err(problem("Неизвестный маршрут правила."));
        }
        let positions = raw.iter().enumerate().filter_map(|(index, value)| editable(value).map(|rule| (index,rule))).collect::<Vec<_>>();
        if op == "rule_add" {
            if positions.iter().any(|(index, value)| value["kind"] == kind && value["value"] == name && (!list(&next.data,"morphocyte-provider-rules").contains(&raw[*index]) || value["route"] == target)) {
                return Err(problem("Такое правило уже добавлено."));
            }
            let point = insert_before_provider_or_default(&raw,list(&next.data,"morphocyte-provider-rules"));
            raw.insert(point,json!(format!("{kind},{name},{target}")));
        } else {
            let index = request["index"].as_u64().unwrap_or(u64::MAX) as usize;
            let Some((point, previous)) = positions.get(index).filter(|(_, rule)| rule["kind"] == kind && rule["value"] == name)
                else { return Err(problem("Список правил изменился. Повтори действие.")); };
            if list(&next.data,"morphocyte-provider-rules").contains(&raw[*point]) {return Err(problem("Это правило задано провайдером и обновляется вместе с подпиской."));}
            match op {
                "rule_remove" => { raw.remove(*point); }
                "rule_route" => raw[*point] = json!(format!("{kind},{name},{target}")),
                "rule_toggle" => {
                    let enabled = previous["enabled"] == true;
                    let line = raw[*point].as_str().unwrap_or_default();
                    raw[*point] = if enabled { json!(format!("# disabled: {line}")) }
                        else { json!(line.trim_start_matches("# disabled: ")) };
                }
                _ => unreachable!(),
            }
        }
        next.set_rules(&raw);
        self.draft = Some(next);
        Ok(())
    }

    fn add_process_rules(&mut self, request: &Value) -> Result<()> {
        let target = text(request, "route");
        if !matches!(target, "VPN" | "DIRECT" | "REJECT") { return Err(problem("Неизвестный маршрут правила.")); }
        let names = list(request, "names");
        if names.is_empty() || names.len() > 512 || !names.iter().all(|name| name.as_str().is_some_and(processes::valid_name)) {
            return Err(problem("Выбери корректные имена запущенных приложений."));
        }
        let mut profile = self.draft.as_ref().or(self.profile.as_ref()).cloned()
            .ok_or_else(|| problem("Сначала загрузи подписку или выбери VPN-профиль."))?;
        let mut rules = list(&profile.data, "rules").to_vec();
        let mut used = rules.iter().filter_map(editable).filter(|rule| rule["kind"] == "PROCESS-NAME")
            .map(|rule| text(&rule, "value").to_lowercase()).collect::<std::collections::HashSet<_>>();
        let additions = names.iter().filter_map(Value::as_str).filter(|name| used.insert(name.to_lowercase()))
            .map(|name| json!(format!("PROCESS-NAME,{name},{target}"))).collect::<Vec<_>>();
        if additions.is_empty() { return Ok(()); }
        let point = insert_before_provider_or_default(&rules,list(&profile.data,"morphocyte-provider-rules"));
        rules.splice(point..point, additions);
        profile.set_rules(&rules);
        self.draft = Some(profile);
        Ok(())
    }

    fn connection_running(&mut self) -> bool {
        let online = self.session.as_mut().is_some_and(Session::running);
        if !online && let Some(mut session)=self.session.take() {
            let failure=session.failure();
            self.recent_core_errors=session.diagnostics().into_iter().take(8).collect();
            drop(session);
            if let Some(test) = self.speed.take() { test.cancel(); }
            self.stop_monitor();
            self.connection_failed(failure.as_ref(),Instant::now());
        }
        online
    }

    fn tray_state(&mut self) -> Value {
        self.collect_subscription();
        self.update.collect();
        let online = self.connection_running();
        json!({"online":online,"tracked":online,"ready":!self.selected.is_empty(),"atlasInstallReady":self.update.ready()})
    }

    fn state(&mut self) -> Value {
        self.collect_subscription();
        self.update.collect();
        let online = self.connection_running();
        let (server_pings, ping_errors, ping_skipped, ping_methods, ping_issue, ping_method, ping_retry_seconds, last_ping, ping_active) = {
            let ping = self.measured.lock().expect("ping state");
            let mut delays = serde_json::Map::new();
            let mut errors = Vec::new();
            let mut skipped = serde_json::Map::new();
            let mut methods = serde_json::Map::new();
            for (name, measurement) in &ping.latest {
                let actual = match measurement { PingResult::Address(_,actual) | PingResult::AddressNoResponse(actual) => *actual,
                    _ if ping.method == Method::Auto => Method::Vpn, _ => ping.method };
                methods.insert(name.clone(),json!(actual.key()));
                match measurement {
                    PingResult::Measured(delay) | PingResult::Address(delay,_) => { delays.insert(name.clone(), json!(delay)); }
                    PingResult::NoResponse | PingResult::AddressNoResponse(_) => { delays.insert(name.clone(), Value::Null); }
                    PingResult::Error => errors.push(name.clone()),
                    PingResult::Skipped(reason) => { skipped.insert(name.clone(), json!(reason)); }
                }
            }
            errors.sort_unstable();
            let retry_seconds = ping.retry_after.map_or(0, |until| until.saturating_duration_since(Instant::now())
                .as_millis().div_ceil(1000) as u32);
            (delays, errors, skipped, methods, ping.issue.clone(), ping.method.key(), retry_seconds,
                ping.last_success.get(&self.selected).copied(),
                if self.ping.as_ref().is_some_and(|batch| !batch.cancelled.load(Ordering::Acquire)) {
                    ping.active.iter().cloned().collect::<Vec<_>>()
                } else { Vec::new() })
        };
        let preferences = json!({"theme":self.settings["Theme"],"interfaceScale":self.settings["InterfaceScale"].as_f64().unwrap_or(1.0),
            "animationsEnabled":self.settings["AnimationsEnabled"] != false,
            "autoCheckUpdates":self.settings["AutoCheckUpdates"] == true,"launchAtSignIn":self.launch_at_sign_in,
            "autoConnectOnOpen":self.settings["AutoConnectOnOpen"] == true,
            "autoConnectOnStartup":self.launch_at_sign_in && self.settings["AutoConnectOnStartup"] == true,
            "autoReconnect":true,"profilePath":self.path.to_string_lossy(),
            "corePath":self.root.join("ThirdPartySource/Engine/sing-box.exe").to_string_lossy(),
            "updateMessage":self.update.message(),"atlasVersion":env!("CARGO_PKG_VERSION")});
        let subscription = self.source().and_then(|value| value.get("Metadata")).map(storage::subscription_view);
        let stats = self.stats.lock().expect("online statistics");
        let speed = self.speed.as_ref().map(speed::Test::display).unwrap_or_default();
        let mut state = json!({
            "nativePreview":true,"theme":self.settings["Theme"].as_str().unwrap_or(THEME),"themes":THEMES,
            "preferences":preferences,"trayAvailable":false,
            "online":online,"tracked":online,"ready":!self.selected.is_empty(),"requiresElevation":!Self::can_tun(),
            "mode":if self.settings["FullTunnel"] == true {"FullTunnel"} else {"Rules"},
            "core":"sing-box","selected":self.selected,"status":if online {"VPN запущен"} else if self.recovery.pending() {"Восстанавливаем VPN…"} else {"VPN выключен"},
            "reconnecting":self.recovery.pending(),"issue":self.issue,"receive":rate(stats.receive),"send":rate(stats.send),
            "latency":last_ping.map(|(delay, _)| format!("{delay} мс")).unwrap_or_else(|| "—".to_owned()),
            "latencyMethod":last_ping.map(|(_, method)| method.key()),
            "maxDownload":speed.speed,"speedAvailable":self.session.as_ref().and_then(Session::speed_channel).is_some(),
            "speedRunning":speed.running,"speedProgress":speed.percent.map(|amount| format!("{amount} %")),
            "speedMessage":speed.message,"healthChecked":stats.health.is_some(),
            "healthOk":stats.health.flatten().is_some(),"servers":self.servers,"rules":self.route_rules(),
            "serverPings":server_pings,"serverPingErrors":ping_errors,
            "serverPingSkipped":ping_skipped,"serverPingMethod":ping_method,
            "serverPingMethods":ping_methods,
            "serverPingActive":ping_active,"subscriptionRefreshing":self.subscription_refresh.is_some(),
            "pingRunning":self.ping.as_ref().is_some_and(|batch| !batch.task.is_finished()),"pingIssue":ping_issue,
            "pingRetrySeconds":ping_retry_seconds,
            "dirty":self.draft.is_some(),"logs":self.logs,"subscription":subscription
        });
        state["sources"]=json!(super::sources::view(&self.settings));
        state["sourceId"]=self.settings["NativeSourceId"].clone();
        state["atlasUpdate"] = json!(self.update.version());
        state["atlasChecking"] = json!(self.update.checking());
        state["atlasInstallRunning"] = json!(self.update.installing());
        state["atlasInstallReady"] = json!(self.update.ready());
        state["atlasInstall"] = json!(self.update.progress());
        state
    }

    pub(crate) fn execute(&mut self, request: &Value) -> Result<Value> {
        let op = text(request,"op");
        match op {
            "state" => {}
            "tray_state" => return Ok(self.tray_state()),
            "tray_power" => {
                if self.connection_running() || self.recovery.pending() { self.disconnect(); }
                else if !self.selected.is_empty() { self.connect_on_startup(); }
                return Ok(self.tray_state());
            }
            "diagnostics_export" => {
                let report=json!({"version":env!("CARGO_PKG_VERSION"),"online":self.connection_running(),
                    "reconnecting":self.recovery.pending(),"serverCount":self.servers.len(),
                    "mode":if self.settings["FullTunnel"]==true {"TUN"} else {"Rules"},
                    "previousCoreErrors":self.recent_core_errors,
                    "currentCoreErrors":self.session.as_ref().map(Session::diagnostics).unwrap_or_default()});
                if let Some(path)=storage::pick_file(self.window,"Сохранить диагностику Морфоцита",true)? {
                    storage::save_file(&path,&serde_json::to_vec_pretty(&report)?)?;
                }
            }
            "check_updates" => self.update.check(),
            "update_install" => self.update.install(&self.root, text(request, "version"))?,
            "update_handoff_failed" => self.update.failed(),
            "shutdown" => { self.disconnect(); }
            "power" => { if self.session.is_some() || self.recovery.pending() { self.disconnect(); } else { self.connect()?; } }
            "restart" => { self.disconnect(); self.connect()?; }
            "speed_start" => {
                if !self.speed.as_ref().is_some_and(speed::Test::running) {
                    let channel = self.session.as_ref().and_then(Session::speed_channel)
                        .ok_or_else(|| problem("Подключи VPN перед замером скорости."))?;
                    if let Some(batch) = self.ping.take() { batch.wait(); }
                    self.speed = Some(speed::Test::start(channel)?);
                }
            }
            "speed_cancel" => {
                if let Some(test) = &self.speed { test.cancel(); }
            }
            "ping_start" => self.ping_start(match request["method"].as_str().unwrap_or("vpn") {
                "auto" => Method::Auto,
                "vpn" => Method::Vpn,
                "tcp" => Method::Tcp,
                "icmp" => Method::Icmp,
                _ => return Err(problem("Неизвестный способ проверки сервера.")),
            })?,
            "ping_cancel" => {
                if let Some(batch) = &self.ping { batch.cancel(); }
            }
            "check" => {
                if self.speed.as_ref().is_some_and(speed::Test::running) {
                    return Err(problem("Дождись окончания замера скорости."));
                }
                let session = self.session.as_ref().ok_or_else(|| problem("Запусти VPN перед проверкой."))?;
                if let Some(batch) = self.ping.take() { batch.wait(); }
                let delay = session.latency(&self.selected);
                if let Ok(value) = &delay {
                    self.measured.lock().expect("ping state").record(&self.selected, Method::Vpn, PingResult::Measured(*value));
                }
                self.stats.lock().expect("online statistics").health = match &delay {
                    Ok(delay) => Some(Some(*delay)),
                    Err(error) if error.is::<ProbeUnavailable>() => Some(None),
                    Err(_) => None,
                };
                self.issue = delay.as_ref().err().map(|error| error_message(error.as_ref())).unwrap_or_default();
                return Ok(json!({"result":delay.ok().map(|value| format!("{value} мс")).unwrap_or_else(|| "Нет ответа".into()),
                    "state":self.state()}));
            }
            "select" => {
                let chosen = text(request, "name");
                if !self.servers.iter().any(|node| text(node, "name") == chosen) {
                    return Err(problem("Профиль сервера не найден."));
                }
                if self.selected != chosen {
                    let old = std::mem::replace(&mut self.selected, chosen.to_owned());
                    if self.session.is_some() {
                        self.disconnect();
                        if let Err(error) = self.connect() {
                            self.selected = old;
                            let _ = self.connect();
                            return Err(error);
                        }
                    }
                    self.settings["NativeSelected"] = json!(self.selected);
                    self.save()?;
                }
            }
            "mode" => {
                let full = match text(request,"mode") {
                    "FullTunnel" => true, "Rules" => false, _ => return Err(problem("Неизвестный режим.")),
                };
                let old = self.settings["FullTunnel"].clone();
                self.settings["FullTunnel"] = json!(full);
                if self.session.is_some() {
                    self.disconnect();
                    if let Err(error) = self.connect() {
                        self.settings["FullTunnel"] = old;
                        let _ = self.connect();
                        return Err(error);
                    }
                }
                self.save()?;
            }
            "theme" => {
                let theme = text(request,"name");
                if !THEMES.contains(&theme) { return Err(problem("Неизвестная тема.")); }
                self.settings["Theme"] = json!(theme);
                self.save()?;
            }
            "preferences" => self.save_preferences(request)?,
            "pick_yaml" | "import_profile" => {
                self.require_saved_routes()?;
                if let Some(path) = storage::pick_file(self.window,"Выбрать VPN-профиль",false)? {
                    self.set_profile_for(Profile::load(&path)?,None,false,Some(json!({"id":random_token()?,"FullTunnel":self.settings["FullTunnel"]})))?;
                }
            }
            "source_remove" => self.remove_source(text(request,"sourceId"))?,
            "source_select" => {
                self.require_saved_routes()?;
                let settings=super::sources::snapshot(&self.settings)?;
                let entry=list(&settings,"NativeSources").iter().find(|entry|text(entry,"id")==text(request,"sourceId"))
                    .cloned().ok_or_else(||problem("Сохранённый профиль не найден."))?;
                let path=storage::resolve(&self.root,text(&entry,"ConfigPath"));
                let source=entry["NativeSubscription"]["ProtectedUrl"].as_str().map(|secret|(secret.to_owned(),entry["NativeSubscription"]["Metadata"].clone()));
                self.set_profile_for(Profile::load(&path)?,source,false,Some(entry))?;
            }
            "subscription_url" => return Ok(json!({"url":self.subscription_url()?})),
            "subscription_save" => {
                let input=text(request,"url").trim();
                let result = if let Err(error)=self.require_saved_routes() {Err(error)}
                else if input.to_ascii_lowercase().starts_with("https://") || input.to_ascii_lowercase().starts_with("happ://add/")
                    || input.to_ascii_lowercase().starts_with("happ://crypt") { self.download_profile(input) }
                else { Profile::parse(input).and_then(|p| self.set_profile_for(p,None,false,Some(json!({"id":random_token()?,"FullTunnel":self.settings["FullTunnel"]})))) };
                return Ok(json!({"applied":result.is_ok(),
                    "message":result.err().map(|error| error_message(error.as_ref())).unwrap_or_else(|| "Подписка сохранена.".into()),
                    "state":self.state()}));
            }
            "refresh" => {
                if self.subscription_refresh.is_some() { return Ok(self.state()); }
                let url = self.subscription_url()?
                    .ok_or_else(|| problem("Сначала добавь ссылку подписки."))?;
                self.download_profile(&url)?;
            }
            "rule_add" | "rule_toggle" | "rule_remove" | "rule_route" => self.edit(op,request)?,
            "route_connection" => self.set_connection_route(request)?,
            "running_apps" => return processes::running_apps(),
            "rule_add_processes" => self.add_process_rules(request)?,
            "apply" => {
                if let Some(profile) = self.draft.clone() {
                    let source = self.source().and_then(|value| value["ProtectedUrl"].as_str()
                        .map(|url| (url.to_owned(),value["Metadata"].clone())));
                    self.set_profile(profile,source,false)?;
                }
            }
            "connections" => {
                self.journal = Default::default();
                if let Some(session) = &self.session {
                    self.journal = super::journal::Journal::from_controller(session.api("connections")?);
                }
                return Ok(self.journal.page(request));
            }
            "journal_page" => return Ok(self.journal.page(request)),
            "journal_close" => {
                self.journal = Default::default();
                return Ok(Value::Null);
            }
            "create_template" => {
                let template = json!({"proxies":[],"proxy-groups":[],"rules":["MATCH,DIRECT"]});
                if let Some(path) = storage::pick_file(self.window,"Сохранить шаблон YAML",true)? {
                    storage::save_file(&path,serde_yaml_ng::to_string(&template)?.as_bytes())?;
                }
            }
            _ => return Err(problem("Эта возможность ещё переносится в самостоятельную сборку.")),
        }
        Ok(self.state())
    }
}

fn subscription_due(metadata:&Value,now_ms:u64)->bool {
    let hours=metadata["updateIntervalHours"].as_u64().unwrap_or(24).clamp(1,720);
    let checked=metadata["checkedAt"].as_u64().unwrap_or(0);
    now_ms.saturating_sub(checked)>=hours*3_600_000
}

fn merge_user_rules(profile:&mut Profile,previous:Option<&Profile>) {
    let mut rules=list(&profile.data,"rules").to_vec();
    if let Some(previous)=previous {
        for rule in list(&previous.data,"rules").iter().rev().filter(|rule|editable(rule).is_some()&&!list(&previous.data,"morphocyte-provider-rules").contains(rule)) {
            if !rules.contains(rule) {rules.insert(0,rule.clone());}
        }
    }
    profile.data["rules"] = Value::Array(rules);
}

fn normalized(path: &Path) -> String { path.to_string_lossy().replace('/', "\\").to_lowercase() }

fn rate(bytes: u64) -> String {
    if bytes < 1024 { return format!("{bytes} Б/с"); }
    let (scale, unit) = match bytes {
        ..1_048_576 => (1024.0, "КБ/с"),
        ..1_073_741_824 => (1_048_576.0, "МБ/с"),
        _ => (1_073_741_824.0, "ГБ/с"),
    };
    format!("{:.1} {unit}",bytes as f64 / scale).replace('.',",")
}

fn insert_before_provider_or_default(rules: &[Value],provider:&[Value]) -> usize {
    rules.iter().position(|rule| provider.contains(rule) || rule.as_str().and_then(|line| line.split_once(','))
        .is_some_and(|(kind, _)| matches!(kind.trim(), "MATCH" | "FINAL"))).unwrap_or(rules.len())
}

fn connection_rule_target(address: &str) -> Option<(&'static str, String)> {
    let address = address.trim();
    let address = address.strip_suffix('.').unwrap_or(address);
    let host = address.parse::<Ipv6Addr>().map(url::Host::Ipv6)
        .or_else(|_| url::Host::parse(address)).ok()?;
    match host {
        url::Host::Ipv4(ip) => Some(("IP-CIDR", format!("{ip}/32"))),
        url::Host::Ipv6(ip) => Some(("IP-CIDR6", format!("{ip}/128"))),
        url::Host::Domain(domain) if domain.len() <= 253 && domain.split('.').all(|label| {
            !label.is_empty() && label.len() <= 63
                && label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                && !label.starts_with('-') && !label.ends_with('-')
        }) => Some(("DOMAIN", domain)),
        _ => None,
    }
}

fn editable(value: &Value) -> Option<Value> {
    let line = value.as_str()?;
    let disabled = line.starts_with("# disabled: ");
    let line = line.trim_start_matches("# disabled: ");
    let [kind,name,route,..] = line.split(',').map(str::trim).collect::<Vec<_>>()[..] else { return None; };
    if !matches!(kind,"DOMAIN"|"DOMAIN-SUFFIX"|"DOMAIN-KEYWORD"|"PROCESS-NAME"|"PROCESS-PATH"|"IP-CIDR"|"IP-CIDR6"|"SRC-IP-CIDR"|"GEOSITE"|"GEOIP"|"DOMAIN-REGEX") {
        return None;
    }
    Some(json!({"kind":kind,"value":name,"route":route,"enabled":!disabled,"folder":""}))
}

fn describe(node: &Value) -> Value {
    let name = text(node,"name");
    let kind = text(node,"type");
    let flag = name.chars().collect::<Vec<_>>().windows(2).find_map(|pair| {
        if pair.iter().all(|character| ('\u{1f1e6}'..='\u{1f1ff}').contains(character)) {
            Some(pair.iter().map(|character| (b'A' + (*character as u32 - 0x1f1e6) as u8) as char).collect::<String>())
        } else { None }
    });
    let code = flag.unwrap_or_else(|| {
        let lower = name.to_lowercase();
        [("авто","AUTO"),("германи","DE"),("финлянди","FI"),("швеци","SE"),("польш","PL"),("нидерланд","NL"),
            ("литв","LT"),("чехи","CZ"),("итали","IT"),("швейцари","CH"),("болгари","BG"),("эстони","EE"),
            ("росси","RU"),("америк","US")].into_iter().find(|(key,_)| lower.contains(key))
            .map_or("",|(_,code)| code).to_owned()
    });
    let label = match kind {
        "xray-profile" | "xray" => super::runtime::xray_label(node),
        "sing-box" => text(node, "sing-box-type").to_owned(),
        _ => kind.to_owned(),
    };
    json!({"name":name,"title":name,"details":label.to_uppercase(),"countryCode":code})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    fn imports_and_refresh_cannot_erase_unsaved_routes_or_start_a_download() {
        let root=std::env::temp_dir().join(format!("atlas-pending-{}",random_token().unwrap()));fs::create_dir(&root).unwrap();
        let mut router=Router::load(root.clone(),0);
        let draft=Profile{data:json!({"rules":["DOMAIN,pending.example,VPN"]})};router.draft=Some(draft.clone());
        for input in ["https://must-not-contact.invalid/sub","vless://00000000-0000-4000-8000-000000000001@example.test:443"] {
            let response=router.execute(&json!({"op":"subscription_save","url":input})).unwrap();
            assert_eq!(response["applied"],false);assert!(text(&response,"message").contains("маршрутов"));
            assert_eq!(router.draft.as_ref().unwrap().data,draft.data);
        }
        assert!(router.download_profile("https://must-not-contact.invalid").is_err());
        assert!(router.execute(&json!({"op":"import_profile"})).is_err());
        assert!(router.execute(&json!({"op":"source_select","sourceId":"other"})).is_err());
        assert!(!root.join("subscription-device-id.dat").exists());assert!(!root.join("native-settings.json").exists());
        assert!(root.canonicalize().unwrap().starts_with(std::env::temp_dir().canonicalize().unwrap()));fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn user_routes_override_provider_rules_from_both_add_controls() {
        let root=std::env::temp_dir().join(format!("atlas-priority-{}",random_token().unwrap()));fs::create_dir(&root).unwrap();
        let mut router=Router::load(root.clone(),0);
        let provider=json!(["DOMAIN-SUFFIX,example.test,DIRECT","DOMAIN,exact.test,DIRECT"]);
        router.profile=Some(Profile{data:json!({"rules":provider,"morphocyte-provider-rules":provider})});
        assert!(router.edit("rule_add",&json!({"kind":"DOMAIN","value":"exact.test","route":"DIRECT"})).is_err(),"identical provider rule must not become an uneditable duplicate");
        router.edit("rule_add",&json!({"kind":"DOMAIN","value":"video.example.test","route":"VPN"})).unwrap();
        router.add_process_rules(&json!({"names":["Browser.exe","Chat.exe"],"route":"VPN"})).unwrap();
        router.edit("rule_add",&json!({"kind":"DOMAIN","value":"exact.test","route":"VPN"})).unwrap();
        let draft=router.draft.as_ref().unwrap();let rules=list(&draft.data,"rules");
        assert_eq!(&rules[..4],&[json!("DOMAIN,video.example.test,VPN"),json!("PROCESS-NAME,Browser.exe,VPN"),json!("PROCESS-NAME,Chat.exe,VPN"),json!("DOMAIN,exact.test,VPN")]);
        assert_eq!(&rules[4..],provider.as_array().unwrap().as_slice());assert_eq!(draft.data["morphocyte-provider-rules"],provider);
        assert!(router.edit("rule_add",&json!({"kind":"DOMAIN","value":"exact.test","route":"DIRECT"})).is_err(),"duplicate user rule must still be rejected");
        assert!(router.route_rules().iter().skip(4).all(|rule|rule["locked"]==true));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn profile_failures_keep_saved_data_and_connection_overrides_keep_provider_rules() {
        let root=std::env::temp_dir().join(format!("atlas-audit-{}",random_token().unwrap()));
        fs::create_dir(&root).unwrap();
        let mut router=Router::load(root.clone(),0);
        let provider=json!("DOMAIN,video.example,VPN");
        let original=Profile{data:json!({"proxies":[{"name":"one","type":"vless","server":"example.test","port":443,
            "uuid":"00000000-0000-4000-8000-000000000001"}],"rules":[provider],"morphocyte-provider-rules":[provider]})};
        router.issue="Ошибка прежнего профиля".to_owned();
        router.set_profile(original.clone(),None,true).unwrap();assert!(router.issue.is_empty());
        assert_eq!(router.route_rules()[0]["locked"],true);
        router.set_connection_route(&json!({"address":"video.example","route":"DIRECT"})).unwrap();
        let draft=router.draft.as_ref().unwrap();
        assert_eq!(list(&draft.data,"rules"),&[json!("DOMAIN,video.example,DIRECT"),provider]);
        router.draft=None;
        let path=router.path.clone();let settings=router.settings.clone();
        let mut too_big=original.clone();too_big.data["unused"]=json!("x".repeat(super::super::profile::MAX_PROFILE));
        assert!(router.set_profile(too_big,None,true).is_err());
        assert_eq!(router.path,path);assert_eq!(router.settings,settings);
        assert_eq!(Profile::load(&path).unwrap().data,original.data);
        fs::remove_file(root.join("native-settings.json")).unwrap();fs::create_dir(root.join("native-settings.json")).unwrap();
        let mut replacement=original.clone();replacement.data["proxies"][0]["name"]=json!("two");
        assert!(router.set_profile(replacement,None,true).is_err());
        assert_eq!(router.profile.as_ref().unwrap().data,original.data);
        assert_eq!(fs::read_dir(root.join("Profiles")).unwrap().count(),1);
        fs::remove_file(path).unwrap();
        fs::remove_dir(root.join("native-settings.json")).unwrap();router.save().unwrap();
        let reload=Router::load(root.clone(),0);assert!(reload.profile.is_none());assert!(!reload.issue.is_empty());
        assert!(root.canonicalize().unwrap().starts_with(std::env::temp_dir().canonicalize().unwrap()));fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore]
    fn cached_sources_keep_independent_rules_and_reclaim_obsolete_profiles() {
        let root=PathBuf::from(std::env::var_os("ATLAS_CHECK_BACKEND").expect("isolated backend"));
        let mut router=Router::load(root.clone(),0);
        let profile=|name:&str,domain:&str| Profile {data:json!({"proxies":[{"name":name,"type":"vless","server":"example.test","port":443,"uuid":"00000000-0000-4000-8000-000000000001"}],"rules":[format!("DOMAIN,{domain},VPN")]})};
        let one=storage::protect_url("https://one.example/sub").unwrap();
        router.set_profile(profile("one","one.example"),Some((one,json!({"title":"one"}))),false).unwrap();
        let first=router.settings["NativeSourceId"].clone();
        let two=storage::protect_url("https://two.example/sub").unwrap();
        router.set_profile(profile("two","two.example"),Some((two,json!({"title":"two"}))),false).unwrap();
        let second=router.settings["NativeSourceId"].clone();
        assert_ne!(first,second);assert_eq!(list(&router.settings,"NativeSources").len(),2);
        router.execute(&json!({"op":"source_select","sourceId":first})).unwrap();
        assert_eq!(router.profile.as_ref().unwrap().data["rules"][0],"DOMAIN,one.example,VPN");
        let source=router.source().unwrap().clone();
        for i in 0..3 {
            let mut profile=router.profile.clone().unwrap();profile.set_rules(&[json!(format!("DOMAIN,one{i}.example,VPN"))]);
            router.set_profile(profile,Some((text(&source,"ProtectedUrl").to_owned(),source["Metadata"].clone())),false).unwrap();
        }
        router.execute(&json!({"op":"source_select","sourceId":second})).unwrap();
        assert_eq!(router.profile.as_ref().unwrap().data["rules"][0],"DOMAIN,two.example,VPN");
        assert_eq!(fs::read_dir(root.join("Profiles")).unwrap().count(),2);
        assert!(!root.join(".runtime-native").read_dir().unwrap().next().is_some());
    }

    #[test]
    #[ignore]
    fn measure_live_batch() {
        use std::io::Read;
        let root = PathBuf::from(std::env::var_os("ATLAS_CHECK_BACKEND").expect("isolated backend"));
        let mut input = String::new();
        io::stdin().take(super::super::profile::MAX_PROFILE as u64+1).read_to_string(&mut input).unwrap();
        let profile = Profile::parse(&input).unwrap();
        let mut router = Router::load(root,0);
        router.selected = text(profile.servers()[0],"name").to_owned();
        router.profile = Some(profile);
        let method = if std::env::var("ATLAS_LIVE_METHOD").ok().as_deref()==Some("vpn") { Method::Vpn } else { Method::Auto };
        let started = Instant::now();
        router.ping_start(method).unwrap();
        if let Some(batch) = router.ping.take() { batch.task.join().unwrap(); }
        let measurements = router.measured.lock().unwrap();
        for (name,result) in &measurements.latest {
            let summary = match result {
                PingResult::Measured(delay) => format!("HTTPS {delay} ms"),
                PingResult::Address(delay,method) => format!("{} {delay} ms",method.key()),
                PingResult::NoResponse => "HTTPS timeout".into(),
                PingResult::AddressNoResponse(method) => format!("{} timeout",method.key()),
                PingResult::Error => "local error".into(),
                PingResult::Skipped(reason) => reason.to_string(),
            };
            println!("{name} | {summary}");
        }
        println!("Completed {} | elapsed {} ms | issue {}",measurements.latest.len(),started.elapsed().as_millis(),measurements.issue);
    }

    #[test]
    fn vpn_batch_switches_to_one_probe_after_socket_shortage() {
        let state = Mutex::new(Measurements::default());
        let simultaneous = std::sync::Barrier::new(2);
        let first_attempt = AtomicBool::new(true);
        let serial = Mutex::new(Vec::new());
        ping_batch(["a", "b", "c", "d"].into_iter(), Method::Vpn, 2, &AtomicBool::new(false), &state, |name| {
            if name == "b" || (name == "a" && first_attempt.swap(false, Ordering::AcqRel)) {
                simultaneous.wait();
                if name == "a" { return Err(io::Error::from_raw_os_error(10055).into()); }
            } else {
                serial.lock().unwrap().push(name.to_owned());
                thread::sleep(Duration::from_millis(10));
            }
            Ok(PingResult::Measured(42))
        });
        let mut completed = serial.lock().unwrap().clone();
        completed.sort();
        assert_eq!(completed, ["a", "c", "d"]);
        assert_eq!(state.lock().unwrap().latest.len(), 4);
    }

    #[test]
    fn fast_ping_worker_continues_while_another_server_is_slow() {
        let state = Mutex::new(Measurements::default());
        let (send, receive) = std::sync::mpsc::channel();
        let receive = Mutex::new(receive);
        ping_batch(["slow", "fast", "next"].into_iter(), Method::Vpn, 2,
            &AtomicBool::new(false), &state, |name| {
                assert!(state.lock().unwrap().active.contains(name));
                if name == "slow" { receive.lock().unwrap().recv_timeout(Duration::from_secs(2)).unwrap(); }
                if name == "next" { send.send(()).unwrap(); }
                Ok(PingResult::Measured(42))
            });
        assert_eq!(state.lock().unwrap().latest.len(),3);
        assert!(state.lock().unwrap().active.is_empty());
    }

    #[test]
    fn startup_refresh_is_nonblocking_preserves_cache_and_discards_stale_results() {
        let root = std::env::temp_dir().join(format!("atlas-startup-{}", random_token().unwrap()));
        fs::create_dir(&root).unwrap();
        let cached = Profile { data: json!({"proxies":[{"name":"cached","type":"ss","server":"127.0.0.1",
            "port":1,"cipher":"aes-128-gcm","password":"test"}],"rules":["MATCH,DIRECT"]}) };
        let mut router = Router::load(root.clone(), 0);
        router.refresh_on_startup();
        assert!(router.subscription_refresh.is_none(), "YAML-only profiles have no subscription to fetch");
        router.profile = Some(cached.clone());
        router.selected = "cached".to_owned();
        router.settings["NativeSubscription"] = json!({"ProtectedUrl":"current"});
        router.settings["ConfigPath"]=json!("Profiles/cached.yaml");router.settings["NativeSourceId"]=json!("test-source");
        let (send, receive) = std::sync::mpsc::channel();
        router.subscription_refresh = Some(SubscriptionRefresh { source_id:"test-source".into(), protected:"current".into(), task:thread::spawn(move || {
            receive.recv().unwrap();
            Err(problem("test offline"))
        }) });
        assert_eq!(router.state()["subscriptionRefreshing"], true);
        assert_eq!(router.selected, "cached");
        send.send(()).unwrap();
        let finish = |router: &mut Router| {
            let deadline = Instant::now()+Duration::from_secs(2);
            while !router.subscription_refresh.as_ref().unwrap().task.is_finished() {
                assert!(Instant::now()<deadline);
                thread::sleep(Duration::from_millis(1));
            }
            router.collect_subscription();
        };
        finish(&mut router);
        assert_eq!(router.profile.as_ref().unwrap().data, cached.data);
        assert!(router.issue.contains("test offline"));
        router.issue.clear();
        let mut updated = cached.clone();
        updated.data["proxies"][0]["port"] = json!(2);
        let downloaded = updated.clone();
        router.subscription_refresh = Some(SubscriptionRefresh { source_id:"test-source".into(), protected:"current".into(),
            task:thread::spawn(move || Ok((downloaded,json!({}),vec![json!("MATCH,DIRECT")]))) });
        finish(&mut router);
        assert_eq!(router.profile.as_ref().unwrap().data, updated.data);
        assert!(router.path.is_file());
        assert_eq!(router.selected, "cached");
        router.subscription_refresh = Some(SubscriptionRefresh { source_id:"test-source".into(), protected:"superseded".into(),
            task:thread::spawn(move || Ok((cached,json!({}),vec![]))) });
        finish(&mut router);
        assert_eq!(router.profile.as_ref().unwrap().data, updated.data);
        assert!(router.issue.is_empty());
        assert!(root.file_name().unwrap().to_string_lossy().starts_with("atlas-startup-"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn keeps_each_servers_last_success_across_methods() {
        let mut measurements = Measurements::default();
        measurements.record("one", Method::Vpn, PingResult::Measured(97));
        measurements.record("two", Method::Vpn, PingResult::Measured(43));
        measurements.method = Method::Icmp;
        measurements.latest.clear();
        measurements.record("one", Method::Icmp, PingResult::NoResponse);
        assert!(matches!(measurements.last_success.get("one"), Some((97, Method::Vpn))));
        measurements.record("one", Method::Icmp, PingResult::Measured(24));
        assert!(matches!(measurements.last_success.get("one"), Some((24, Method::Icmp))));
        assert!(matches!(measurements.last_success.get("two"), Some((43, Method::Vpn))));
    }

    #[test]
    fn automatic_checks_keep_the_actual_measurement_method() {
        let mut measurements = Measurements { method:Method::Auto,..Default::default() };
        measurements.record("address",Method::Auto,PingResult::Address(97,Method::Tcp));
        measurements.record("tunnel",Method::Auto,PingResult::Measured(243));
        assert_eq!(measurements.last_success["address"],(97,Method::Tcp));
        assert_eq!(measurements.last_success["tunnel"],(243,Method::Vpn));
    }

    #[test]
    fn retries_one_socket_shortage_and_keeps_the_result() {
        let stop = AtomicBool::new(false);
        let mut calls = 0;
        let delay = retry_ping(&stop, Duration::from_millis(1), || {
            calls += 1;
            if calls == 1 { return Err(io::Error::from_raw_os_error(10055).into()); }
            Ok(42)
        }).unwrap();
        assert_eq!((calls, delay), (2, 42));
    }

    #[test]
    fn persistent_socket_shortage_pauses_the_batch_without_overwriting_completed_results() {
        let stop = AtomicBool::new(false);
        let mut calls = 0;
        let error = retry_ping::<()>(&stop, Duration::ZERO, || {
            calls += 1;
            Err(io::Error::from_raw_os_error(10055).into())
        }).unwrap_err();
        assert_eq!(calls, 2);
        let mut measurements = Measurements::default();
        measurements.latest.insert("server".to_owned(), PingResult::Measured(42));
        measurements.record_issue(error.as_ref());
        assert!(measurements.retry_after.is_some_and(|until| until > Instant::now()));
        assert!(matches!(measurements.latest.get("server"), Some(PingResult::Measured(42))));
    }

    #[test]
    fn a_cancelled_batch_does_not_retry() {
        let stop = AtomicBool::new(false);
        let mut calls = 0;
        let error = retry_ping::<()>(&stop, PING_RETRY_DELAY, || {
            calls += 1;
            stop.store(true, Ordering::Release);
            Err(io::Error::from_raw_os_error(10055).into())
        }).unwrap_err();
        assert!(socket_exhausted(error.as_ref()));
        assert_eq!(calls, 1);
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    #[test]
    fn subscription_schedule_handles_future_clocks_and_missing_intervals() {
        let stamp=1_000_000_000;
        let metadata=json!({"checkedAt":stamp,"updateIntervalHours":2});
        assert!(!subscription_due(&metadata,stamp+7_199_999));assert!(subscription_due(&metadata,stamp+7_200_000));
        assert!(!subscription_due(&metadata,stamp-1));
        assert!(!subscription_due(&json!({"checkedAt":stamp}),stamp+86_399_999));
        assert!(subscription_due(&json!({"checkedAt":stamp}),stamp+86_400_000));
    }
    #[test]
    fn removing_sources_keeps_shared_and_external_files_and_respects_in_use_profiles() {
        let root = std::env::temp_dir().join(format!("atlas-sources-{}",random_token().unwrap()));
        fs::create_dir(&root).unwrap();
        let mut router = Router::load(root.clone(),0);
        let profile = Profile{data:json!({"proxies":[{"type":"ss","name":"saved","server":"example.test","port":443,"cipher":"aes-128-gcm","password":"test"}],"rules":[]})};
        router.set_profile(profile.clone(),None,true).unwrap();
        let file = router.path.clone();
        let current = text(&router.settings,"NativeSourceId").to_owned();
        let mut shared = router.settings["NativeSources"][0].clone();
        shared["id"] = json!("shared");
        let external = root.join("Profiles/native-personal.yaml");
        fs::write(&external,b"original").unwrap();
        let entries = router.settings["NativeSources"].as_array_mut().unwrap();
        entries.push(shared);
        entries.push(json!({"id":"external","ConfigPath":"Profiles/native-personal.yaml"}));
        for n in 0..31 { entries.push(json!({"id":format!("entry-{n}")})); }
        assert_eq!(entries.len(),34);
        router.set_profile_for(profile.clone(),None,true,Some(json!({"id":"extra"}))).unwrap();
        assert_eq!(list(&router.settings,"NativeSources").len(),35);
        router.remove_source("extra").unwrap();
        assert!(file.exists());
        router.set_profile_for(profile.clone(),None,true,Some(json!({"id":current,"ConfigPath":file}))).unwrap();
        router.draft = Some(profile);
        assert!(router.remove_source("external").is_err());
        router.draft = None;
        router.execute(&json!({"op":"source_remove","sourceId":"external"})).unwrap();
        assert!(external.exists());
        assert!(router.remove_source("external").is_err());
        router.recovery.manual(true);
        router.recovery.schedule(Instant::now());
        assert!(router.remove_source(&current).is_err());
        router.remove_source("shared").unwrap();
        assert!(file.exists());
        router.disconnect();
        router.settings["AutoConnectOnOpen"] = json!(true);
        router.remove_source(&current).unwrap();
        assert!(!file.exists());
        drop(router);
        let mut again = Router::load(root.clone(),0);
        // Keep the saved preference visible even though there is nothing to connect yet.
        assert_eq!(again.execute(&json!({"op":"state"})).unwrap()["preferences"]["autoConnectOnOpen"], true);
        assert!(again.profile.is_none() && again.selected.is_empty() && !again.auto_connect(false));
        assert_eq!(list(&again.settings,"NativeSources").len(),31);
        drop(again);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn removal_fails_without_losing_the_profile_if_saving_is_blocked() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = std::env::temp_dir().join(format!("atlas-remove-{}",random_token().unwrap()));
        fs::create_dir(&root).unwrap();
        let mut router = Router::load(root.clone(),0);
        let profile = Profile{data:json!({"proxies":[{"type":"ss","name":"test","server":"example.test","port":443}],"rules":[]})};
        router.set_profile(profile,None,true).unwrap();
        let current = text(&router.settings,"NativeSourceId").to_owned();
        let lock = fs::OpenOptions::new().read(true).share_mode(0).open(root.join("native-settings.json")).unwrap();
        assert!(router.remove_source(&current).is_err());
        assert!(router.path.is_file() && router.profile.is_some());
        assert_eq!(router.settings["NativeSourceId"],current);
        drop(lock);
        drop(router);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inactive_source_updates_keep_active_profile_drafts_and_selections() {
        let root=std::env::temp_dir().join(format!("atlas-schedule-{}",random_token().unwrap()));fs::create_dir(&root).unwrap();
        let profile=|name:&str|Profile{data:json!({"proxies":[{"name":name,"type":"ss","server":"example.test","port":443,"cipher":"aes-128-gcm","password":"test"}],"rules":[]})};
        let mut router=Router::load(root.clone(),0);
        router.set_profile(profile("active"),None,true).unwrap();
        router.settings=super::super::sources::snapshot(&router.settings).unwrap();
        let active_id=router.settings["NativeSourceId"].clone();let active_path=router.path.clone();
        let old=root.join("Profiles/native-0123456789ab.yaml");storage::save_file(&old,serde_yaml_ng::to_string(&profile("old").data).unwrap().as_bytes()).unwrap();
        let secret=storage::protect_url("https://example.test/no-network").unwrap();
        let target=json!({"id":"inactive","ConfigPath":"Profiles/native-0123456789ab.yaml","NativeSelected":"old","FullTunnel":true,"NativeSubscription":{"ProtectedUrl":secret}});
        router.settings["NativeSources"].as_array_mut().unwrap().push(target.clone());
        router.draft=Some(profile("unsaved"));
        router.cache_subscription(profile("new"),secret,json!({"checkedAt":42,"updateIntervalHours":1}),target).unwrap();
        assert_eq!(router.path,active_path);assert_eq!(router.selected,"active");assert_eq!(router.settings["NativeSourceId"],active_id);
        assert_eq!(router.draft.as_ref().unwrap().servers()[0]["name"],"unsaved");
        let settings=storage::load(&root);let entry=list(&settings,"NativeSources").iter().find(|e|e["id"]=="inactive").unwrap();
        assert_eq!(entry["FullTunnel"],true);assert_eq!(Profile::load(&storage::resolve(&root,text(entry,"ConfigPath"))).unwrap().servers()[0]["name"],"new");
        assert!(!old.exists());assert!(!root.join("subscription-device-id.dat").exists());
        let unchanged_path=entry["ConfigPath"].clone();let target=entry.clone();let secret=text(&target["NativeSubscription"],"ProtectedUrl").to_owned();
        router.cache_subscription(profile("new"),secret,json!({"checkedAt":43}),target).unwrap();
        let settings=storage::load(&root);let entry=list(&settings,"NativeSources").iter().find(|e|e["id"]=="inactive").unwrap();
        assert_eq!(entry["ConfigPath"],unchanged_path,"unchanged subscription must not rewrite its profile file");
        drop(router);fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod crash_integration_tests {
    use super::*;
    #[test]
    #[ignore]
    fn real_core_exit_schedules_recovery_and_manual_power_cancels_it() {
        let root=PathBuf::from(std::env::var_os("ATLAS_CHECK_BACKEND").expect("isolated backend"));
        let profile=Profile::parse(&json!({"remarks":"local","outbounds":[{"protocol":"freedom"}]}).to_string()).unwrap();
        let mut session=Session::start_probe(&root,&profile,&profile.servers(),None).unwrap();session.abort_for_test();
        let mut router=Router::load(root,0);router.profile=Some(profile);router.selected="local".into();router.session=Some(session);router.recovery.manual(true);
        assert!(!router.connection_running());assert!(router.recovery.pending());assert!(router.session.is_none());
        let state=router.execute(&json!({"op":"power"})).unwrap();assert_eq!(state["online"],false);assert!(!router.recovery.pending());assert!(!router.recovery.wanted);
        assert!(!router.recent_core_errors.is_empty());
    }
}

#[cfg(test)]
mod legacy_cache_tests {
    use super::*;
    #[test]
    fn inactive_refresh_keeps_legacy_external_file_and_uses_a_managed_cache() {
        let workspace=std::env::temp_dir().join(format!("atlas-legacy-{}",random_token().unwrap()));let root=workspace.join("backend");fs::create_dir_all(&root).unwrap();
        let profile=Profile{data:json!({"proxies":[{"name":"legacy","type":"ss","server":"example.test","port":443,"cipher":"aes-128-gcm","password":"test"}],"rules":[]})};
        let original=workspace.join("legacy.yaml");storage::save_file(&original,serde_yaml_ng::to_string(&profile.data).unwrap().as_bytes()).unwrap();
        let target=json!({"id":"legacy","ConfigPath":original.to_string_lossy(),"NativeSelected":"legacy"});
        let mut router=Router::load(root.clone(),0);router.settings["NativeSources"]=json!([target]);
        let target=router.settings["NativeSources"][0].clone();router.cache_subscription(profile,storage::protect_url("https://example.test/no-network").unwrap(),json!({}),target).unwrap();
        assert!(original.is_file());let path=storage::resolve(&root,text(&router.settings["NativeSources"][0],"ConfigPath"));assert!(path.starts_with(root.join("Profiles")));assert!(path.is_file());
        drop(router);assert!(workspace.file_name().unwrap().to_string_lossy().starts_with("atlas-legacy-"));fs::remove_dir_all(workspace).unwrap();
    }
}

#[cfg(test)]
mod repeated_audit_tests {
    use super::*;
    fn synthetic(port:u16)->Profile {Profile{data:json!({"proxies":[{"name":"one","type":"ss","server":"example.test","port":port,"cipher":"aes-128-gcm","password":"test"}],"rules":["DOMAIN,user.example,VPN"]})}}
    #[test]
    fn active_subscription_refresh_is_still_updated_after_a_restart() {
        let root=std::env::temp_dir().join(format!("atlas-refresh-disk-{}",random_token().unwrap()));fs::create_dir(&root).unwrap();
        let mut router=Router::load(root.clone(),0);let secret=storage::protect_url("https://example.test/no-request").unwrap();
        router.set_profile(synthetic(1000),Some((secret.clone(),json!({"checkedAt":1}))),true).unwrap();
        let target=super::super::sources::snapshot(&router.settings).unwrap()["NativeSources"][0].clone();
        let id=target["id"].clone();let old=router.path.clone();
        router.set_profile_for(synthetic(2000),Some((secret,json!({"checkedAt":2}))),true,Some(target)).unwrap();
        assert_eq!(router.profile.as_ref().unwrap().servers()[0]["port"],2000);
        assert_eq!(Profile::load(&router.path).unwrap().servers()[0]["port"],2000,"provider changes were kept only in RAM");
        drop(router);let mut router=Router::load(root.clone(),0);assert_eq!(router.settings["NativeSourceId"],id);
        assert_eq!(router.profile.as_ref().unwrap().servers()[0]["port"],2000);
        let path=router.path.clone();let target=super::super::sources::snapshot(&router.settings).unwrap()["NativeSources"][0].clone();
        router.set_profile_for(synthetic(2000),None,true,Some(target)).unwrap();assert_eq!(router.path,path,"unchanged profile must reuse its cache");
        assert!(!old.exists()||old==path);drop(router);fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod repeated_audit_failure_tests {
    use super::*;
    #[test]
    fn initial_failure_keeps_requested_connection_and_manual_stop_cancels_it() {
        let root=std::env::temp_dir().join(format!("atlas-initial-failure-{}",random_token().unwrap()));fs::create_dir(&root).unwrap();
        let mut router=Router::load(root.clone(),0);router.recovery.manual(true);
        router.connection_failed(&std::io::Error::from(std::io::ErrorKind::NetworkUnreachable),Instant::now());assert!(router.recovery.pending());
        router.execute(&json!({"op":"power"})).unwrap();assert!(!router.recovery.wanted);assert!(!router.recovery.pending());
        router.connect_on_startup();assert!(!router.issue.is_empty());drop(router);fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn failed_refresh_cannot_overwrite_the_previous_cached_profile() {
        let root=std::env::temp_dir().join(format!("atlas-refresh-failure-{}",random_token().unwrap()));fs::create_dir(&root).unwrap();
        let make=|port|Profile{data:json!({"proxies":[{"type":"ss","name":"one","server":"example.test","port":port,"cipher":"aes-128-gcm","password":"test"}],"rules":[]})};
        let mut router=Router::load(root.clone(),0);let secret=storage::protect_url("https://example.test/no-network").unwrap();router.set_profile(make(1000),Some((secret.clone(),json!({}))),true).unwrap();
        let target=super::super::sources::snapshot(&router.settings).unwrap()["NativeSources"][0].clone();let old=router.path.clone();
        fs::remove_file(root.join("native-settings.json")).unwrap();fs::create_dir(root.join("native-settings.json")).unwrap();
        assert!(router.set_profile_for(make(2000),Some((secret,json!({}))),true,Some(target)).is_err());
        assert_eq!(Profile::load(&old).unwrap().servers()[0]["port"],1000);assert_eq!(router.profile.as_ref().unwrap().servers()[0]["port"],1000);
        assert_eq!(fs::read_dir(root.join("Profiles")).unwrap().count(),1);drop(router);fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod repeated_audit_stress {
    use super::*;
    use windows::Win32::System::Threading::{GetCurrentProcess,GetProcessHandleCount};
    #[test]
    #[ignore]
    fn repeated_subscription_updates_keep_one_cache_and_survive_restart() {
        fn handles()->u32{let mut count=0;unsafe{GetProcessHandleCount(GetCurrentProcess(),&mut count).unwrap();}count}
        let root=std::env::temp_dir().join(format!("atlas-refresh-stress-{}",random_token().unwrap()));fs::create_dir(&root).unwrap();
        let make=|port:u16|Profile{data:json!({"proxies":(0..53).map(|i|json!({"name":format!("node-{i}"),"type":"ss","server":"example.test","port":port,"cipher":"aes-128-gcm","password":"test"})).collect::<Vec<_>>(),"rules":["DOMAIN,user.example,VPN"]})};
        let secret=storage::protect_url("https://example.test/no-network").unwrap();let mut router=Router::load(root.clone(),0);
        router.set_profile(make(1000),Some((secret.clone(),json!({"checkedAt":0}))),true).unwrap();let id=router.settings["NativeSourceId"].clone();let mut baseline=0;
        for cycle in 0..128u16 {
            let target=super::super::sources::snapshot(&router.settings).unwrap()["NativeSources"][0].clone();
            router.set_profile_for(make(2000+cycle),Some((secret.clone(),json!({"checkedAt":cycle}))),true,Some(target)).unwrap();
            // Windows directory enumeration can briefly retain a delete-pending
            // entry although remove_file succeeded; require bounded convergence.
            let mut cached=0;
            for _ in 0..20 {
                cached=fs::read_dir(root.join("Profiles")).unwrap().count();
                if cached==1{break;}std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(cached,1);assert_eq!(router.settings["NativeSourceId"],id);
            let count=handles();if cycle==8{baseline=count;}
            if cycle>=8{assert!(count<=baseline+4,"subscription refresh leaked handles: {baseline} -> {count}");}
            if cycle%16==0{println!("refresh={cycle} handles={count} profiles=53 cached-files=1");}
        }
        drop(router);let router=Router::load(root.clone(),0);assert_eq!(router.profile.as_ref().unwrap().servers().len(),53);
        assert_eq!(router.profile.as_ref().unwrap().servers()[0]["port"],2127);assert!(!root.join("subscription-device-id.dat").exists());
        drop(router);fs::remove_dir_all(root).unwrap();
    }
}
