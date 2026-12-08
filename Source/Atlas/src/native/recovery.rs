use std::{sync::atomic::{AtomicBool, Ordering}, time::{Duration, Instant}};
use windows::Win32::{Foundation::HANDLE, NetworkManagement::IpHelper::*, Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC}};

const DELAYS: [u64; 4] = [2, 5, 15, 30];

#[derive(Default)]
pub(super) struct Recovery {
    pub wanted: bool,
    attempts: usize,
    due: Option<Instant>,
    stable_since: Option<Instant>,
}

impl Recovery {
    pub fn manual(&mut self, wanted: bool) { *self = Self { wanted, ..Self::default() }; }
    pub fn schedule(&mut self, now: Instant) {
        if self.wanted && self.due.is_none() && self.attempts < DELAYS.len() {
            self.due = Some(now + Duration::from_secs(DELAYS[self.attempts]));
        }
        self.stable_since = None;
    }
    pub fn ready(&mut self, now: Instant) -> bool {
        if self.due.is_some_and(|due| now >= due) {
            self.due = None; self.attempts += 1; return self.wanted;
        }
        false
    }
    pub fn resource_backoff(&mut self, now: Instant) {
        self.schedule(now);
        if let Some(due)=self.due.as_mut(){*due=(*due).max(now+Duration::from_secs(30));}
    }
    pub fn connected(&mut self, now: Instant) { self.due = None; self.stable_since = Some(now); }
    pub fn stable(&mut self, now: Instant) {
        if self.stable_since.is_some_and(|start| now.duration_since(start) >= Duration::from_secs(120)) {
            self.attempts = 0;
        }
    }
    pub fn pending(&self) -> bool { self.wanted && self.due.is_some() }
    pub fn exhausted(&self) -> bool { self.wanted && self.attempts >= DELAYS.len() && self.due.is_none() }
}

// Windows notifies about changes; no network requests or per-server watchdogs.
pub(super) struct NetworkWatch {
    changed: Box<AtomicBool>,
    handles: Vec<HANDLE>,
    fingerprint: Vec<String>,
    last_tick: u64,
    last_awake: u64,
    last_check: Instant,
    events: NetworkEvents,
}

unsafe extern "system" fn interface_change(context: *const core::ffi::c_void, _: *const MIB_IPINTERFACE_ROW, _: MIB_NOTIFICATION_TYPE) {
    if !context.is_null() { unsafe { &*context.cast::<AtomicBool>() }.store(true, Ordering::Release); }
}
unsafe extern "system" fn address_change(context: *const core::ffi::c_void, _: *const MIB_UNICASTIPADDRESS_ROW, _: MIB_NOTIFICATION_TYPE) {
    if !context.is_null() { unsafe { &*context.cast::<AtomicBool>() }.store(true, Ordering::Release); }
}

unsafe extern "system" fn route_change(context: *const core::ffi::c_void, _: *const MIB_IPFORWARD_ROW2, _: MIB_NOTIFICATION_TYPE) {
    if !context.is_null() { unsafe { &*context.cast::<AtomicBool>() }.store(true, Ordering::Release); }
}

#[derive(Default)]
struct NetworkEvents {started:Option<Instant>,due:Option<Instant>,resumed:bool}
impl NetworkEvents {
    fn record(&mut self,now:Instant,resumed:bool) {
        let start=*self.started.get_or_insert(now);
        self.due=Some((now+Duration::from_secs(2)).min(start+Duration::from_secs(5)));
        self.resumed|=resumed;
    }
    fn ready(&mut self,now:Instant)->Option<bool> {
        if !self.due.is_some_and(|due|now>=due){return None;}
        let resumed=self.resumed;*self=Self::default();Some(resumed)
    }
}

impl NetworkWatch {
    pub fn new() -> Self {
        let changed = Box::new(AtomicBool::new(false));
        let context = Some((&*changed as *const AtomicBool).cast());
        let mut handles = Vec::new();
        unsafe {
            let mut handle = HANDLE::default();
            if NotifyIpInterfaceChange(AF_UNSPEC, Some(interface_change), context, false, &mut handle).0 == 0 { handles.push(handle); }
            let mut handle = HANDLE::default();
            if NotifyUnicastIpAddressChange(AF_UNSPEC, Some(address_change), context, false, &mut handle).0 == 0 { handles.push(handle); }
        }
        unsafe {
            let mut handle=HANDLE::default();
            if NotifyRouteChange2(AF_UNSPEC,Some(route_change),context.unwrap(),false,&mut handle).0==0 {handles.push(handle);}
        }
        Self { changed, handles, fingerprint: fingerprint(), last_tick:unsafe { windows::Win32::System::SystemInformation::GetTickCount64() }, last_awake:awake_time(), last_check: Instant::now(), events:NetworkEvents::default() }
    }
    pub fn changed(&mut self, now: Instant) -> bool {
        let wall = unsafe { windows::Win32::System::SystemInformation::GetTickCount64() };
        let awake = awake_time();
        let resumed = slept(wall.saturating_sub(self.last_tick),awake.saturating_sub(self.last_awake));
        self.last_tick = wall; self.last_awake = awake;
        if self.changed.swap(false,Ordering::AcqRel)||resumed{self.events.record(now,resumed);}
        let settled=self.events.ready(now);
        if settled.is_some() || (self.handles.len() < 3 && now.duration_since(self.last_check) >= Duration::from_secs(30)) {
            self.last_check = now;
            let current = fingerprint();
            let different = current != self.fingerprint;
            self.fingerprint = current;
            return different || settled==Some(true);
        }
        false
    }
}

impl Drop for NetworkWatch {
    fn drop(&mut self) {
        // Cancel waits for callbacks before their context is freed.
        for handle in self.handles.drain(..) { unsafe { let _ = CancelMibChangeNotify2(handle); } }
    }
}

#[link(name="kernel32")]
unsafe extern "system" { fn QueryUnbiasedInterruptTime(time: *mut u64) -> i32; }
fn awake_time() -> u64 { let mut time=0; unsafe {QueryUnbiasedInterruptTime(&mut time);};time }
fn slept(total_ms:u64,awake_100ns:u64)->bool { total_ms.saturating_sub(awake_100ns/10_000)>5_000 }

fn fingerprint() -> Vec<String> {
    let physical = super::adapters().into_iter().filter(|row| row.hardware && row.up && matches!(row.kind, 6 | 71))
        .map(|row| row.index).collect::<Vec<_>>();
    let mut result = physical.iter().map(|index| format!("if:{index}")).collect::<Vec<_>>();
    let mut table = std::ptr::null_mut::<MIB_UNICASTIPADDRESS_TABLE>();
    unsafe {
        if GetUnicastIpAddressTable(AF_UNSPEC, &mut table).0 == 0 && !table.is_null() {
            for row in std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize) {
                if !physical.contains(&row.InterfaceIndex) { continue; }
                let address = match row.Address.si_family {
                    AF_INET => format!("{:?}", row.Address.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes()),
                    AF_INET6 => format!("{:?}", row.Address.Ipv6.sin6_addr.u.Byte),
                    _ => continue,
                };
                result.push(format!("{}:{address}", row.InterfaceIndex));
            }
            FreeMibTable(table.cast());
        }
    }
    let mut routes=std::ptr::null_mut::<MIB_IPFORWARD_TABLE2>();
    unsafe {
        if GetIpForwardTable2(AF_UNSPEC,&mut routes).0==0 && !routes.is_null() {
            for row in std::slice::from_raw_parts((*routes).Table.as_ptr(),(*routes).NumEntries as usize) {
                if row.DestinationPrefix.PrefixLength!=0 || !physical.contains(&row.InterfaceIndex){continue;}
                let hop=match row.NextHop.si_family {
                    AF_INET=>format!("{:?}",row.NextHop.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes()),
                    AF_INET6=>format!("{:?}",row.NextHop.Ipv6.sin6_addr.u.Byte),_=>continue,
                };
                result.push(format!("route:{}:{}:{hop}",row.InterfaceIndex,row.Metric));
            }
            FreeMibTable(routes.cast());
        }
    }
    result.sort(); result.dedup(); result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn socket_exhaustion_waits_before_allocating_another_core() {
        let now=Instant::now();let mut policy=Recovery::default();policy.manual(true);policy.resource_backoff(now);
        assert!(!policy.ready(now+Duration::from_secs(29)));assert!(policy.ready(now+Duration::from_secs(30)));
    }
    #[test]
    fn blocking_operations_are_not_mistaken_for_sleep() {
        assert!(!slept(60_000,600_000_000));assert!(slept(60_000,10_000_000));assert!(!slept(1000,10_000_000));
    }
    #[test]
    fn retries_are_bounded_and_manual_stop_cancels_them() {
        let mut policy = Recovery::default(); let mut now = Instant::now();
        policy.manual(true);
        for seconds in DELAYS {
            policy.schedule(now); assert!(!policy.ready(now));
            now += Duration::from_secs(seconds); assert!(policy.ready(now));
            policy.connected(now); // An immediate crash must not reset the attempt budget.
        }
        policy.schedule(now); assert!(policy.exhausted()); assert!(!policy.pending());
        policy.manual(true); policy.schedule(now); policy.manual(false);
        assert!(!policy.ready(now + Duration::from_secs(60)));
        policy.manual(true); policy.schedule(now); assert!(policy.ready(now + Duration::from_secs(2)));
        policy.connected(now); policy.stable(now + Duration::from_secs(120));
        policy.schedule(now); assert!(policy.pending());
    }
}

#[cfg(test)]
mod repeated_audit_tests {
    use super::*;
    #[test]
    fn continuous_network_notifications_cannot_postpone_recovery_forever() {
        let start=Instant::now();let mut events=NetworkEvents::default();
        for second in 0..5 {let now=start+Duration::from_secs(second);events.record(now,false);assert_eq!(events.ready(now),None);}
        events.record(start+Duration::from_secs(5),false);assert_eq!(events.ready(start+Duration::from_secs(5)),Some(false));
    }
    #[test]
    fn wake_is_delivered_once_after_network_settles_even_with_unchanged_addresses() {
        let start=Instant::now();let mut events=NetworkEvents::default();events.record(start,true);
        assert_eq!(events.ready(start),None);events.record(start+Duration::from_secs(1),false);
        assert_eq!(events.ready(start+Duration::from_secs(3)),Some(true));assert_eq!(events.ready(start+Duration::from_secs(4)),None);
    }
}
