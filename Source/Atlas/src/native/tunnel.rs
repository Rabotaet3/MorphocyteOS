use super::{Result,problem};
use super::profile::{Profile,list,text};
use serde_json::{Value,json};
use std::{collections::{BTreeMap,BTreeSet},path::Path};

#[derive(Default)]
struct Names {out:BTreeMap<String,String>,dns:BTreeMap<String,String>,input:BTreeMap<String,String>,sets:BTreeMap<String,String>}
fn array(value:&Value,key:&str)->Result<Vec<Value>> {
    match value.get(key) {None|Some(Value::Null)=>Ok(vec![]),Some(Value::Array(v))=>Ok(v.clone()),_=>Err(problem(format!("Поле {key} в custom-tunnel-config должно быть списком.")))}
}
fn definition(value:&mut Value,key:&str,map:&mut BTreeMap<String,String>,prefix:&str,index:usize)->Result<()> {
    if !value.is_object(){return Err(problem("Некорректная запись в настройках туннеля."));}
    let name=format!("{prefix}-{index}");
    if value.get(key).is_none()||value[key]=="" {value[key]=json!(name);return Ok(());}
    let tag=value.get(key).and_then(Value::as_str).filter(|s|!s.is_empty()&&s.len()<=256&&!s.chars().any(char::is_control)).ok_or_else(||problem("Настройка туннеля содержит неправильный тег."))?.to_owned();
    if map.insert(tag,name.clone()).is_some(){return Err(problem("В настройках туннеля повторяется тег."));}value[key]=json!(name);Ok(())
}
fn reference(value:&mut Value,map:&BTreeMap<String,String>) {
    match value {Value::String(s)=>if let Some(name)=map.get(s){*s=name.clone();},Value::Array(a)=>for item in a {reference(item,map);},_=>{}}
}
fn rewrite(value:&mut Value,names:&Names,dns:bool,rule:bool) {
    match value {
        Value::Array(values)=>for value in values {rewrite(value,names,dns,rule);},
        Value::Object(object)=>for (key,value) in object {
            match key.as_str() {
                "outbound"|"outbounds"|"default"|"detour"=>reference(value,&names.out),
                "inbound"=>reference(value,&names.input),"rule_set"=>reference(value,&names.sets),
                "final"=>reference(value,if dns {&names.dns}else{&names.out}),
                "server" if dns&&rule=>reference(value,&names.dns),
                "domain_resolver"|"default_domain_resolver"=>{if value.is_string(){reference(value,&names.dns);}else if let Some(server)=value.get_mut("server"){reference(server,&names.dns);}},
                _=>{}
            }
            rewrite(value,names,dns,rule||key=="rules");
        },_=>{}
    }
}
fn actions(value:&mut Value,block:&BTreeSet<String>,dns:&BTreeSet<String>) {
    match value {
        Value::Array(a)=>for v in a {actions(v,block,dns);},
        Value::Object(o)=>{
            let action=o.get("outbound").and_then(Value::as_str).and_then(|tag|if block.contains(tag){Some("reject")}else if dns.contains(tag){Some("hijack-dns")}else{None});
            if let Some(action)=action {o.remove("outbound");o.insert("action".into(),json!(action));}
            if let Some(v)=o.get_mut("rules"){actions(v,block,dns);}
        },_=>{}
    }
}
fn unconditional(rule:&Value)->bool {
    rule.as_object().is_some_and(|o|o.keys().all(|k|matches!(k.as_str(),"action"|"outbound"|"udp_disable_domain_unmapping"|"override_address"|"override_port")))
}
fn migrate_tun(input:&mut Value)->Result<()> {
    for (old4,old6,new) in [("inet4_address","inet6_address","address"),("inet4_route_address","inet6_route_address","route_address"),("inet4_route_exclude_address","inet6_route_exclude_address","route_exclude_address")] {
        let mut values=Vec::new();let object=input.as_object_mut().ok_or_else(||problem("Некорректный TUN-вход."))?;
        if !object.contains_key(old4)&&!object.contains_key(old6) {continue;}
        for key in [new,old4,old6] {if let Some(value)=object.remove(key){match value {Value::Array(a)=>values.extend(a),Value::String(_)=>values.push(value),_=>return Err(problem("Адрес TUN должен быть строкой или списком."))}}}
        object.insert(new.into(),json!(values));
    }
    Ok(())
}
fn migrate_inbound(input:&mut Value,tag:&str,rules:&mut Vec<Value>) {
    let Some(object)=input.as_object_mut() else {return;};
    if let Some(strategy)=object.remove("domain_strategy").filter(|v|v!="as_is"&&v!="") {rules.push(json!({"inbound":[tag],"action":"resolve","strategy":strategy}));}
    let sniff=object.remove("sniff");let timeout=object.remove("sniff_timeout");
    object.remove("sniff_override_destination");object.remove("sniff_enabled");object.remove("sniff_metadata_only");
    if sniff==Some(json!(true)){let mut rule=json!({"inbound":[tag],"action":"sniff"});if let Some(timeout)=timeout{rule["timeout"]=timeout;}rules.push(rule);}
}
fn migrate_dns_rules(dns:&mut Value,outputs:&mut [Value],config:&mut Value,names:&Names)->Result<()> {
    let mut retained=Vec::new();
    for mut rule in array(dns,"rules")? {
        let Some(mut target)=rule.get("outbound").cloned() else {retained.push(rule);continue;};reference(&mut target,&names.out);
        let mut server=rule.get("server").cloned().ok_or_else(||problem("У DNS-правила с outbound не указан сервер."))?;reference(&mut server,&names.dns);
        rule.as_object_mut().ok_or_else(||problem("Некорректное DNS-правило."))?.remove("outbound");
        if rule.as_object().unwrap().keys().any(|k|!matches!(k.as_str(),"server"|"action"|"strategy"|"disable_cache"|"client_subnet")) {
            return Err(problem("Устаревшее DNS-правило одновременно ограничивает выход и домены. Обнови custom-tunnel-config у провайдера."));
        }
        let applies=|tag:&str|target=="any"||target.as_str()==Some(tag)||target.as_array().is_some_and(|a|a.iter().any(|v|v==tag));
        let mut resolver=json!({"server":server});for key in ["strategy","disable_cache","client_subnet"]{if let Some(value)=rule.get(key){resolver[key]=value.clone();}}
        for outbound in outputs.iter_mut().chain(config["outbounds"].as_array_mut().expect("native outbounds").iter_mut()) {
            if outbound.is_object()&&applies(text(outbound,"tag"))&&outbound.get("server").is_some()&&outbound.get("domain_resolver").is_none(){outbound["domain_resolver"]=resolver.clone();}
        }
    }
    dns["rules"]=json!(retained);Ok(())
}
// Native controller/probe ports and the Xray bootstrap path remain owned by the app.
// Provider data supplies the tunnel, DNS, policy and any additional outbound graph.
pub(super) fn configure(root:&Path,profile:&Profile,config:&mut Value,selected:&str,tunnel:bool,full:bool,mut protected_rules:usize,user_rules:usize)->Result<()> {
    let custom=&profile.data["morphocyte-tunnel"];
    // Clash kernel bypasses differ from a DIRECT outbound: they must reach the
    // TUN driver itself. Keep explicit native settings authoritative.
    let native_exclusions=custom.get("route_exclude_address").is_some()
        || list(custom,"inbounds").iter().find(|row|text(row,"type")=="tun")
            .is_some_and(|row|row.get("route_exclude_address").is_some());
    if tunnel && !native_exclusions {
        if let Some(excluded)=profile.data["tun"].get("route-exclude-address").filter(|value|!value.is_null()) {
            if !excluded.as_array().is_some_and(|values|values.iter().all(Value::is_string)) {
                return Err(problem("Исключения TUN в Clash должны быть списком IP-подсетей."));
            }
            if let Some(input)=config["inbounds"].as_array_mut().and_then(|values|values.iter_mut().find(|row|row["type"]=="tun"&&row["tag"]=="atlas-tun")) {
                if input.get("route_exclude_address").is_none(){input["route_exclude_address"]=excluded.clone();}
            }
        }
    }
    if custom.is_null(){return Ok(());}
    let object=custom.as_object().ok_or_else(||problem("custom-tunnel-config должен быть JSON-объектом."))?;
    fn has_tag(value:&Value,prefix:&str)->bool {match value {Value::Object(o)=>text(value,"tag").starts_with(prefix)||o.values().any(|v|has_tag(v,prefix)),Value::Array(a)=>a.iter().any(|v|has_tag(v,prefix)),_=>false}}
    let mut namespace="atlas-provider".to_owned();
    while has_tag(config,&namespace)||has_tag(custom,&namespace){namespace.push('x');}
    let mut names=Names::default();let mut outputs=array(custom,"outbounds")?;let mut inputs=array(custom,"inbounds")?;
    let mut block=BTreeSet::new();let mut dns_out=BTreeSet::new();let mut native_inputs=vec![];let mut overrides=BTreeMap::new();let mut endpoints=array(custom,"endpoints")?;
    let final_tag=text(&custom["route"],"final");
    let local_count=outputs.iter().filter(|v|matches!(text(v,"type"),"socks"|"http")&&matches!(text(v,"server"),"127.0.0.1"|"::1"|"localhost")).count();
    let mut seen=BTreeSet::new();
    for (i,outbound) in outputs.iter_mut().enumerate() {
        if !outbound.is_object(){return Err(problem("Некорректный выход в настройках туннеля."));}
        if outbound.get("tag").is_none(){outbound["tag"]=json!(format!("unnamed-{i}"));}
        let old=text(outbound,"tag").to_owned();if !seen.insert(old.clone()){return Err(problem("В настройках туннеля повторяется тег выхода."));}let kind=text(outbound,"type").to_owned();
        let bridge=matches!(kind.as_str(),"socks"|"http")&&matches!(text(outbound,"server"),"127.0.0.1"|"::1"|"localhost")&&(local_count==1||old==final_tag);
        if bridge {names.out.insert(old,selected.to_owned());*outbound=Value::Null;continue;}
        if kind=="block" {block.insert(old);*outbound=Value::Null;continue;}
        if kind=="dns" {dns_out.insert(old);*outbound=Value::Null;continue;}
        if kind=="wireguard"&&outbound.get("local_address").is_some() {
            let mut endpoint=json!({"type":"wireguard","tag":old,"address":outbound["local_address"],"private_key":outbound["private_key"]});
            for (from,to) in [("system_interface","system"),("interface_name","name"),("mtu","mtu"),("detour","detour"),("bind_interface","bind_interface"),("workers","workers")] {if let Some(value)=outbound.get(from){endpoint[to]=value.clone();}}
            let mut peer=json!({"address":outbound["server"],"port":outbound["server_port"],"public_key":outbound["peer_public_key"],"allowed_ips":["0.0.0.0/0","::/0"]});
            for (from,to)in [("pre_shared_key","pre_shared_key"),("reserved","reserved")] {if let Some(value)=outbound.get(from){peer[to]=value.clone();}}
            endpoint["peers"]=outbound.get("peers").cloned().unwrap_or_else(||json!([peer]));endpoints.push(endpoint);*outbound=Value::Null;continue;
        }
        definition(outbound,"tag",&mut names.out,&format!("{namespace}-out"),i)?;
        if kind=="direct" {let mut options=json!({});for key in ["override_address","override_port"]{if let Some(value)=outbound.as_object_mut().unwrap().remove(key){options[key]=value;}}if options.as_object().unwrap().len()>0{overrides.insert(text(outbound,"tag").to_owned(),options);}}
    }
    let mut tun_count=0;let mut inbound_actions=Vec::new();
    for (i,input) in inputs.iter_mut().enumerate() {
        if text(input,"type")=="tun" {
            migrate_tun(input)?;
            let tag=if tun_count==0 {"atlas-tun".to_owned()}else{format!("atlas-provider-tun-{tun_count}")};
            migrate_inbound(input,&tag,&mut inbound_actions);
            if let Some(old)=input["tag"].as_str(){if names.input.insert(old.to_owned(),tag.clone()).is_some(){return Err(problem("В настройках туннеля повторяется тег входа."));}}
            if tunnel && tun_count>0 {let mut extra=input.clone();extra["tag"]=json!(tag);if extra.get("interface_name").is_none(){extra["interface_name"]=json!(format!("MorphocyteExtra{tun_count}"));}native_inputs.push(extra);}
            if tunnel && tun_count==0 {
                let managed=config["inbounds"].as_array_mut().and_then(|a|a.iter_mut().find(|v|text(v,"tag")=="atlas-tun")).ok_or_else(||problem("TUN-вход не создан."))?;
                for (key,value) in input.as_object().ok_or_else(||problem("Некорректный TUN-вход."))? {if !matches!(key.as_str(),"tag"|"interface_name"){managed[key]=value.clone();}}
                managed["interface_name"]=json!("MorphocyteTUN");
            }
            tun_count+=1;
        }else{definition(input,"tag",&mut names.input,&format!("{namespace}-in"),i)?;let tag=text(input,"tag").to_owned();migrate_inbound(input,&tag,&mut inbound_actions);native_inputs.push(input.clone());}
    }
    for(i,endpoint)in endpoints.iter_mut().enumerate(){definition(endpoint,"tag",&mut names.out,&format!("{namespace}-endpoint"),i)?;}
    let mut sets=array(&custom["route"],"rule_set")?;
    for(i,set)in sets.iter_mut().enumerate(){definition(set,"tag",&mut names.sets,&format!("{namespace}-set"),i)?;}
    if !custom["dns"].is_null()&&!custom["dns"].is_string()&&!custom["dns"].is_object(){return Err(problem("Поле dns в custom-tunnel-config должно быть адресом или объектом."));}
    let mut custom_dns=custom["dns"].as_object().cloned().map(Value::Object);
    if let Some(dns)=&mut custom_dns {
        let mut servers=array(dns,"servers")?;
        for(i,server)in servers.iter_mut().enumerate(){
            if server.is_string(){*server=json!({"address":server.as_str().unwrap(),"tag":format!("dns-{i}")});}
            if server.get("type").is_none(){
                let address=server["address"].as_str().ok_or_else(||problem("DNS-сервер в custom-tunnel-config не содержит адреса."))?;
                let mut converted=if address=="fakeip" {json!({"type":"fakeip","inet4_range":dns["fakeip"]["inet4_range"].as_str().unwrap_or("198.18.0.0/15"),"inet6_range":dns["fakeip"]["inet6_range"].as_str().unwrap_or("fc00::/18")})}
                    else {super::compat::dns(&Profile{data:json!({"morphocyte-tunnel":{"dns":address}})})?["servers"][0].clone()};
                converted["tag"]=server["tag"].as_str().map(|s|json!(s)).unwrap_or_else(||json!(format!("dns-{i}")));
                for key in ["detour","strategy","client_subnet"]{if let Some(value)=server.get(key){converted[key]=value.clone();}}
                if converted.get("domain_resolver").is_some(){converted["domain_resolver"]=json!("atlas-compat-bootstrap");}
                if let Some(resolver)=server.get("address_resolver") {converted["domain_resolver"]=resolver.clone();}
                if let Some(strategy)=server.get("address_strategy"){let resolver=converted.get("domain_resolver").cloned().unwrap_or(json!("atlas-compat-bootstrap"));converted["domain_resolver"]=json!({"server":resolver,"strategy":strategy});}
                *server=converted;
            }
            if server.get("tag").is_none(){server["tag"]=json!(format!("dns-{i}"));}
            definition(server,"tag",&mut names.dns,&format!("{namespace}-dns"),i)?;
        }
        if dns.get("final").is_none(){dns["final"]=servers.iter().find(|s|s["type"]!="fakeip").map(|s|s["tag"].clone()).unwrap_or_else(||config["dns"]["final"].clone());}
        dns.as_object_mut().unwrap().remove("fakeip");
        dns["servers"]=json!(servers);migrate_dns_rules(dns,&mut outputs,config,&names)?;rewrite(dns,&names,true,false);
        let native_final=config["dns"]["final"].clone();let original_servers=list(&config["dns"],"servers").to_vec();
        for(key,value)in dns.as_object().unwrap(){if key!="servers"&&key!="rules"{config["dns"][key]=value.clone();}}
        let extra=list(dns,"servers");let mut merged=original_servers;merged.extend_from_slice(extra);
        if !merged.iter().any(|v|v["tag"]=="atlas-compat-bootstrap"){merged.push(json!({"type":"local","tag":"atlas-compat-bootstrap"}));}
        config["dns"]["servers"]=json!(merged);
        let mut rules=vec![];
        if list(config,"inbounds").iter().any(|v|v["tag"]=="atlas-bootstrap") {rules.push(json!({"inbound":["atlas-bootstrap"],"action":"route","server":native_final}));}
        rules.extend(array(dns,"rules")?);config["dns"]["rules"]=json!(rules);
        let final_dns=config["dns"]["final"].clone();config["route"]["default_domain_resolver"]=final_dns;
        // A proxy endpoint must resolve before DNS can travel through that proxy.
        for outbound in config["outbounds"].as_array_mut().expect("native outbounds") {
            if outbound["server"].as_str().is_some_and(|s|s.parse::<std::net::IpAddr>().is_err())&&outbound.get("domain_resolver").is_none(){outbound["domain_resolver"]=native_final.clone();}
        }
    }
    for output in outputs.iter_mut().filter(|v|!v.is_null()){rewrite(output,&names,true,false);}
    config["outbounds"].as_array_mut().expect("native outbounds").extend(outputs.into_iter().filter(|v|!v.is_null()));
    if !sets.is_empty(){for set in &mut sets{rewrite(set,&names,false,false);}let mut existing=list(&config["route"],"rule_set").to_vec();existing.extend(sets);config["route"]["rule_set"]=json!(existing);}
    if !endpoints.is_empty(){for endpoint in &mut endpoints{rewrite(endpoint,&names,false,false);}config["endpoints"]=json!(endpoints);}
    if !tunnel {prune(config,&namespace);return Ok(());}
    for input in &mut native_inputs{rewrite(input,&names,false,false);}
    config["inbounds"].as_array_mut().expect("native inbounds").extend(native_inputs);
    let mut interfaces=BTreeSet::new();for input in list(config,"inbounds").iter().filter(|v|text(v,"type")=="tun") {let name=text(input,"interface_name").to_lowercase();if !name.is_empty()&&!interfaces.insert(name){return Err(problem("В настройках туннеля повторяется имя сетевого интерфейса."));}}
    if !inbound_actions.is_empty(){let rules=config["route"]["rules"].as_array_mut().expect("native rules");let point=protected_rules.saturating_sub(2).min(rules.len());protected_rules+=inbound_actions.len();rules.splice(point..point,inbound_actions);}
    let mut route=custom["route"].clone();
    if !route.is_null() {
        if !route.is_object(){return Err(problem("Поле route в custom-tunnel-config должно быть объектом."));}
        let final_block=block.contains(text(&route,"final"));let final_dns=dns_out.contains(text(&route,"final"));
        actions(&mut route["rules"],&block,&dns_out);rewrite(&mut route,&names,false,true);
        let mut provider=array(&route,"rules")?;if !full {provider.retain(|rule|!unconditional(rule));}
        fn apply_overrides(rule:&mut Value,options:&BTreeMap<String,Value>){if let Some(extra)=options.get(text(rule,"outbound")){for(key,value)in extra.as_object().unwrap(){rule[key]=value.clone();}}if let Some(children)=rule.get_mut("rules").and_then(Value::as_array_mut){for child in children{apply_overrides(child,options);}}}
        for rule in &mut provider{apply_overrides(rule,&overrides);}
        if full&&(final_block||final_dns){provider.push(json!({"action":if final_block {"reject"}else{"hijack-dns"}}));route.as_object_mut().unwrap().remove("final");}
        let rules=config["route"]["rules"].as_array_mut().expect("native rules");
        let point=(protected_rules+user_rules).min(rules.len());rules.splice(point..point,provider);
        for (key,value) in route.as_object().unwrap(){if !matches!(key.as_str(),"rules"|"rule_set")&&(key!="final"||full){config["route"][key]=value.clone();}}
        if full&&let Some(options)=overrides.get(text(&route,"final")){let mut rule=options.clone();rule["action"]=json!("route");rule["outbound"]=route["final"].clone();config["route"]["rules"].as_array_mut().unwrap().push(rule);}
    }
    let root_keys=["dns","inbounds","outbounds","route","experimental","log","ntp","certificate","endpoints","services"];
    for (key,value) in object {
        if root_keys.contains(&key.as_str()) {continue;}
        if let Some(input)=config["inbounds"].as_array_mut().and_then(|a|a.iter_mut().find(|v|v["tag"]=="atlas-tun")){input[key]=value.clone();}
    }
    for key in ["ntp","certificate","services"] {if let Some(value)=custom.get(key){let mut value=value.clone();rewrite(&mut value,&names,false,false);config[key]=value;}}
    if let Some(log)=custom.get("log"){let mut log=log.clone();if let Some(log)=log.as_object_mut(){log.remove("output");}config["log"]=log;}
    if let Some(experimental)=custom["experimental"].as_object(){
        for (key,value)in experimental{if key!="clash_api" {config["experimental"][key]=value.clone();}}
        if config["experimental"]["cache_file"]["enabled"]==true {
            let hash=custom.to_string().bytes().fold(0xcbf29ce484222325u64,|h,b|(h^u64::from(b)).wrapping_mul(0x100000001b3));let cache=root.join("Cache");std::fs::create_dir_all(&cache)?;
            config["experimental"]["cache_file"]["path"]=json!(cache.join(format!("tunnel-{hash:016x}.db")).to_string_lossy());
        }
    }
    prune(config,&namespace);Ok(())
}
// URL-test groups and other provider outbounds are started only if reachable.
fn prune(config:&mut Value,namespace:&str) {
    fn refs(value:&Value,needed:&mut BTreeSet<String>) {
        match value {Value::Array(a)=>for value in a {refs(value,needed);},Value::Object(o)=>for (key,value)in o {
            if matches!(key.as_str(),"outbound"|"outbounds"|"detour"|"default"|"final") {
                if let Some(tag)=value.as_str(){needed.insert(tag.to_owned());}
                if let Some(a)=value.as_array(){for tag in a.iter().filter_map(Value::as_str){needed.insert(tag.to_owned());}}
            }
            refs(value,needed);
        },_=>{}}
    }
    let mut needed=BTreeSet::new();for key in ["dns","route","inbounds","ntp","services"]{refs(&config[key],&mut needed);}
    loop {let before=needed.len();for definition in list(config,"outbounds").iter().chain(list(config,"endpoints")){if needed.contains(text(definition,"tag")){refs(definition,&mut needed);}}if needed.len()==before{break;}}
    for key in ["outbounds","endpoints"]{if let Some(values)=config[key].as_array_mut(){values.retain(|v|!text(v,"tag").starts_with(namespace)||needed.contains(text(v,"tag")));}}
}
#[cfg(test)]
mod tests {
    use super::*;
    fn base()->Value {json!({"inbounds":[{"type":"tun","tag":"atlas-tun","interface_name":"MorphocyteTUN","mtu":1280},{"type":"direct","tag":"atlas-bootstrap"}],"outbounds":[{"type":"direct","tag":"DIRECT"},{"type":"vless","tag":"selected","server":"vpn.example"}],"dns":{"servers":[{"type":"local","tag":"atlas-resolver"}],"final":"atlas-resolver"},"route":{"rules":[{"inbound":["atlas-bootstrap"],"action":"hijack-dns"},{"domain":["user.example"],"outbound":"selected"}],"final":"DIRECT"},"experimental":{"clash_api":{"external_controller":"127.0.0.1:12345","secret":"native"}}})}
    #[test]
    fn full_template_maps_bridge_dns_rules_and_preserves_owned_services(){
        let profile=Profile{data:json!({"rules":["DOMAIN,user.example,VPN"],"morphocyte-tunnel":{"inbounds":[{"type":"tun","tag":"provider-tun","interface_name":"OtherTun","mtu":1400}],"outbounds":[{"type":"socks","tag":"proxy","server":"127.0.0.1","server_port":10808},{"type":"direct","tag":"DIRECT"},{"type":"block","tag":"reject"}],"dns":{"servers":[{"type":"https","tag":"remote","server":"1.1.1.1","detour":"proxy"}],"final":"remote","rules":[{"domain":["example.test"],"server":"remote"}]},"route":{"rules":[{"inbound":["provider-tun"],"domain_suffix":["example.test"],"outbound":"proxy"},{"domain":["blocked.test"],"outbound":"reject"}],"final":"proxy"},"experimental":{"clash_api":{"secret":"provider"}}}})};
        let mut config=base();configure(Path::new("."),&profile,&mut config,"selected",true,true,1,1).unwrap();
        assert_eq!(config["inbounds"][0]["mtu"],1400);assert_eq!(config["inbounds"][0]["interface_name"],"MorphocyteTUN");assert_eq!(config["experimental"]["clash_api"]["secret"],"native");
        assert_eq!(config["route"]["rules"][1]["domain"][0],"user.example");assert_eq!(config["route"]["rules"][2]["inbound"][0],"atlas-tun");assert_eq!(config["route"]["rules"][2]["outbound"],"selected");assert_eq!(config["route"]["rules"][3]["action"],"reject");
        assert_eq!(config["dns"]["rules"][0]["server"],"atlas-resolver");assert_eq!(config["dns"]["servers"][1]["detour"],"selected");assert_eq!(config["outbounds"][1]["domain_resolver"],"atlas-resolver");assert_eq!(config["route"]["final"],"selected");
    }
    #[test]
    fn rules_mode_ignores_provider_catch_all_and_probes_never_create_extra_tun(){
        let p=Profile{data:json!({"rules":[],"morphocyte-tunnel":{"mtu":1420,"inbounds":[{"type":"tun","tag":"tun"}],"route":{"rules":[{"outbound":"DIRECT"}],"final":"DIRECT"}}})};
        let mut config=base();configure(Path::new("."),&p,&mut config,"selected",true,false,1,0).unwrap();assert_eq!(config["route"]["rules"].as_array().unwrap().len(),2);assert_eq!(config["route"]["final"],"DIRECT");assert_eq!(config["inbounds"][0]["mtu"],1420);
        let mut probe=base();probe["inbounds"]=json!([]);configure(Path::new("."),&p,&mut probe,"selected",false,false,0,0).unwrap();assert!(list(&probe,"inbounds").is_empty());
    }
    #[test]
    fn provider_tags_cannot_rewrite_native_group_members_and_dns_rules_keep_their_target(){
        let p=Profile{data:json!({"morphocyte-tunnel":{"outbounds":[{"type":"socks","tag":"proxy","server":"127.0.0.1","server_port":10808},{"type":"direct","tag":"selected"},{"type":"direct","tag":"atlas-provider-out-1"}],"dns":{"servers":[{"tag":"local","address":"local"}],"rules":[{"outbound":"proxy","server":"local"}]},"route":{"final":"proxy"}}})};
        let mut config=base();config["outbounds"].as_array_mut().unwrap().push(json!({"type":"selector","tag":"VPN","outbounds":["selected"]}));
        configure(Path::new("."),&p,&mut config,"selected",true,true,1,1).unwrap();
        assert_eq!(config["outbounds"][2]["outbounds"],json!(["selected"]));assert_eq!(config["route"]["final"],"selected");
        assert_eq!(config["outbounds"][1]["domain_resolver"]["server"],"atlas-providerx-dns-0");
    }
}

#[cfg(test)]
mod clash_exclusion_tests {
    use super::*;
    fn config()->Value {json!({"inbounds":[{"type":"tun","tag":"atlas-tun","interface_name":"MorphocyteTUN","stack":"gvisor","mtu":1280},{"type":"direct","tag":"atlas-bootstrap"}],"outbounds":[{"type":"direct","tag":"DIRECT"},{"type":"direct","tag":"selected"}],"dns":{"servers":[{"type":"local","tag":"local"}],"final":"local"},"route":{"rules":[],"final":"DIRECT"},"experimental":{"clash_api":{"external_controller":"127.0.0.1:12345","secret":"native"}}})}
    #[test]
    fn clash_route_exclude_addresses_reach_the_native_tun() {
        let expected=json!(["198.51.100.10/32","2001:db8::1/128"]);let profile=Profile{data:json!({"tun":{"enable":true,"route-exclude-address":expected}})};
        let mut value=config();configure(Path::new("."),&profile,&mut value,"selected",true,true,0,0).unwrap();
        assert_eq!(value["inbounds"][0]["route_exclude_address"],expected);
        assert_eq!(value["inbounds"][0]["interface_name"],"MorphocyteTUN");assert_eq!(value["inbounds"][0]["stack"],"gvisor");
        assert!(value["inbounds"][1].get("route_exclude_address").is_none());
    }
    #[test]
    fn explicit_native_tun_exclusions_can_override_or_clear_clash_exclusions() {
        for replacement in [json!([]),json!(["203.0.113.1/32"])] {
            let profile=Profile{data:json!({"tun":{"route-exclude-address":["198.51.100.10/32"]},"morphocyte-tunnel":{"route_exclude_address":replacement}})};
            let mut value=config();configure(Path::new("."),&profile,&mut value,"selected",true,false,0,0).unwrap();assert_eq!(value["inbounds"][0]["route_exclude_address"],replacement);
        }
    }
    #[test]
    fn probes_do_not_create_tun_or_copy_kernel_exclusions() {
        let profile=Profile{data:json!({"tun":{"route-exclude-address":["198.51.100.10/32"]}})};let mut value=config();value["inbounds"]=json!([{"type":"http","tag":"atlas-tun","listen":"127.0.0.1","listen_port":12345}]);
        configure(Path::new("."),&profile,&mut value,"selected",false,false,0,0).unwrap();assert_eq!(value["inbounds"].as_array().unwrap().len(),1);assert!(value["inbounds"][0].get("route_exclude_address").is_none());
    }
    #[test]
    fn malformed_clash_exclusions_are_rejected_before_tun_start() {
        for excluded in [json!(false),json!([42]),json!({"ip":"198.51.100.10"})] {
            let profile=Profile{data:json!({"tun":{"route-exclude-address":excluded}})};let mut value=config();assert!(configure(Path::new("."),&profile,&mut value,"selected",true,true,0,0).is_err());
        }
    }
}
