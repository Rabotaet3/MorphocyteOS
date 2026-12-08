use super::{Result,random_token};
use super::storage;
use serde_json::{Value,json};
pub(super) fn snapshot(settings:&Value)->Result<Value> {
    let mut settings=settings.clone();
    let mut entries=settings["NativeSources"].as_array().cloned().unwrap_or_default();
    let mut id=settings["NativeSourceId"].as_str().unwrap_or_default().to_owned();
    if settings["ConfigPath"].as_str().is_some_and(|s|!s.is_empty()) {
        if id.is_empty() {id=random_token()?;}
        let entry=json!({"id":id,"ConfigPath":settings["ConfigPath"],"NativeSubscription":settings["NativeSubscription"],"NativeSelected":settings["NativeSelected"],"FullTunnel":settings["FullTunnel"]});
        if let Some(position)=entries.iter().position(|v|v["id"]==id) {entries[position]=entry;} else {entries.push(entry);}
        settings["NativeSourceId"]=json!(id);
    }
    settings["NativeSources"]=json!(entries);Ok(settings)
}
pub(super) fn find_url(settings:&Value,url:&str)->Option<Value> {
    let canonical=|value:&str| storage::subscription_address(value).ok().map(|u|u.to_string());
    let wanted=canonical(url)?;
    settings["NativeSources"].as_array()?.iter().find(|entry| entry["NativeSubscription"]["ProtectedUrl"].as_str()
        .and_then(|p|storage::read_url(p).ok()).and_then(|url|canonical(&url)).as_deref()==Some(&wanted)).cloned()
}
pub(super) fn view(settings:&Value)->Vec<Value> {
    settings["NativeSources"].as_array().map_or_else(Vec::new,|entries|entries.iter().enumerate().map(|(i,entry)|json!({"id":entry["id"],
        "title":entry["NativeSubscription"]["Metadata"]["title"].as_str().filter(|s|!s.is_empty()).map(str::to_owned).unwrap_or_else(||format!("Профиль {}",i+1))})).collect())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn switching_snapshots_keeps_rules_paths_and_selection_separate() {
        let mut s=snapshot(&json!({"ConfigPath":"Profiles/one.yaml","NativeSelected":"one","FullTunnel":false})).unwrap();
        let first=s["NativeSourceId"].clone();
        s["NativeSourceId"]=json!("two");s["ConfigPath"]=json!("Profiles/two.yaml");s["NativeSelected"]=json!("two");
        s=snapshot(&s).unwrap();assert_eq!(s["NativeSources"].as_array().unwrap().len(),2);
        assert_eq!(s["NativeSources"][0]["id"],first);assert_eq!(s["NativeSources"][0]["ConfigPath"],"Profiles/one.yaml");
        assert_eq!(snapshot(&s).unwrap()["NativeSources"].as_array().unwrap().len(),2);
    }
}
