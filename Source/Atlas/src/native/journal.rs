use super::profile::{list, text};
use serde_json::{Value,json};
use std::net::{IpAddr, SocketAddr};

const PAGE_SIZE: usize = 100;

#[derive(Default)]
pub(super) struct Journal {
    rows: Vec<Row>,
}

struct Row {
    address: String,
    fields: [String; 5],
    search: String,
}

impl Journal {
    pub fn from_controller(mut data: Value) -> Self {
        let Some(entries) = data.get_mut("connections").and_then(Value::as_array_mut) else { return Self::default() };
        let rows = entries.drain(..).map(|entry| {
            let metadata = &entry["metadata"];
            let host = text(metadata,"host");
            let host = if host.is_empty() { text(metadata,"destinationIP") } else { host };
            let port = metadata["destinationPort"].as_u64().or_else(|| text(metadata,"destinationPort").parse().ok())
                .and_then(|port| u16::try_from(port).ok()).filter(|port| *port != 0);
            let destination = match port {
                Some(port) if !host.is_empty() => host.parse::<IpAddr>()
                    .map(|ip| SocketAddr::new(ip, port).to_string()).unwrap_or_else(|_| format!("{host}:{port}")),
                _ => host.to_owned(),
            };
            let fields = [
                text(metadata,"processPath").rsplit(['\\','/']).next().unwrap_or_default().to_owned(),
                destination, text(metadata,"network").to_uppercase(), text(&entry,"rule").to_owned(),
                list(&entry,"chains").iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ← "),
            ];
            Row { address:host.to_owned(), search:fields.join(" ").to_lowercase(), fields }
        }).collect();
        Self { rows }
    }

    pub fn page(&self, request: &Value) -> Value {
        let query = text(request,"query").trim().to_lowercase();
        let mut matches: Vec<_> = self.rows.iter().filter(|row| query.is_empty() || row.search.contains(&query)).collect();
        if let Some(column) = ["process","address","protocol","rule","route"].iter().position(|key| *key == text(request,"sort")) {
            matches.sort_by_cached_key(|row| row.fields[column].to_lowercase());
            if request["reverse"] == true { matches.reverse(); }
        }
        let page = (request["page"].as_u64().unwrap_or(0) as usize).min(matches.len().saturating_sub(1) / PAGE_SIZE);
        let offset = page * PAGE_SIZE;
        let rows = matches.iter().skip(offset).take(PAGE_SIZE).map(|row| {
            let [process, destination, network, rule, route] = &row.fields;
            json!({"process":process, "address":row.address, "destination":destination,
                "network":network, "rule":rule, "route":route})
        }).collect::<Vec<_>>();
        json!({"rows":rows,"page":page,"offset":offset,"matched":matches.len(),"total":self.rows.len()})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn search_and_sort_cover_all_rows_before_pagination() {
        let mut connections = (0..1100).map(|i|json!({"metadata":{"processPath":format!("app-{i}.exe")}})).collect::<Vec<_>>();
        connections.push(json!({"metadata":{"processPath":r"C:\game\Игра.exe","destinationIP":"::1","destinationPort":"443","network":"udp"},"chains":["DIRECT"]}));
        let journal = Journal::from_controller(json!({"connections":connections}));
        let first = journal.page(&json!({}));
        assert_eq!(list(&first,"rows").len(),100);
        assert_eq!(first["total"],1101);
        let found = journal.page(&json!({"query":"ИГРА","page":99}));
        assert_eq!(found["matched"],1);
        assert_eq!(found["page"],0);
        assert_eq!(found["rows"][0]["destination"],"[::1]:443");
        assert_eq!(found["rows"][0]["address"],"::1");
        assert_eq!(journal.page(&json!({"sort":"route","reverse":true}))["rows"][0]["route"],"DIRECT");
        assert_eq!(journal.page(&json!({"page":11}))["rows"][0]["network"],"UDP");
        assert_eq!(journal.page(&json!({"query":"missing"}))["matched"],0);
    }
}
