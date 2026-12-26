//! Successful delivery samples that have not yet been merged into the
//! active 0.62.x profile. No files, addresses or credentials are kept here.
use super::{number, provider::Provider, servers, tunnel};
use serde_json::{Value, json};

#[derive(Clone, Default)]
pub(super) struct Measurements {
    // Same order as Provider::ALL. Zero means no successful sample.
    speeds: [u32;3],
    server: Option<(String, &'static str, u32)>,
}

fn same_route(a: &Value, b: &Value) -> bool {
    ["outputMode","activeServerId","deliveryAuto","routeAuto","remoteBindName","remoteBindAddress","tunnelProvider"]
        .iter().all(|key| a[*key] == b[*key])
}

pub(super) fn same_server(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a,b) {
        (None,None) => true,
        (Some(a),Some(b)) if a == b => true,
        (Some(a),Some(b)) => {
            let (Some(a), Some(b)) = (a.as_object(),b.as_object()) else { return false };
            a.iter().filter(|(k,_)| k.as_str() != "channelKbps")
                .eq(b.iter().filter(|(k,_)| k.as_str() != "channelKbps"))
        }
        _ => false,
    }
}

pub(super) fn same_servers(a: &Value, b: &Value) -> bool {
    let (a,b) = (servers::list(a), servers::list(b));
    a.len() == b.len() && a.iter().zip(b).all(|(a,b)| same_server(Some(a),Some(b)))
}

impl Measurements {
    pub fn tunnel(&mut self, before: &tunnel::Status, after: &tunnel::Status) {
        for (index,provider) in Provider::ALL.into_iter().enumerate() {
            let rate = after.measured(provider);
            if rate > 50 && before.measured(provider) != rate { self.speeds[index] = rate; }
        }
    }

    pub fn report(&mut self, config: &Value, report: &Value) {
        if report["running"] != false { return; }
        for (index,provider) in Provider::ALL.into_iter().enumerate() {
            let key = provider.key();
            let rate = number(&report["results"][key]["kbps"]);
            if rate <= 50 { continue; }
            let previous = number(&config["tunnelSpeeds"][key]);
            self.speeds[index] = if previous == 0 { rate }
                else { (u64::from(previous)+u64::from(rate)).div_ceil(2) as u32 };
        }
    }

    pub fn server(&mut self, id: &str, via_vpn: bool, kbps: u32) {
        if !id.is_empty() && kbps > 0 {
            self.server = Some((id.to_owned(), if via_vpn { "vpn" } else { "direct" }, kbps));
        }
    }

    pub fn changed(&mut self, before: &Value, next: &Value) {
        if !same_route(before,next) {
            *self = Self::default();
            return;
        }
        if before["tunnelSpeeds"] != next["tunnelSpeeds"] { self.speeds.fill(0); }
        if let Some((id, ..)) = &self.server && servers::find(before,id) != servers::find(next,id) {
            self.server = None;
        }
    }

    pub fn patch(&self, before: &Value, config: &Value) -> Option<Value> {
        if self.server.is_none() && self.speeds == [0;3] { return None; }
        if !same_route(before,config) { return None; }
        let mut patch = json!({});
        if self.speeds != [0;3] && before["tunnelSpeeds"] == config["tunnelSpeeds"] {
            let mut rates = config["tunnelSpeeds"].clone();
            if !rates.is_object() { rates = json!({}); }
            for (provider,rate) in Provider::ALL.into_iter().zip(self.speeds) {
                if rate > 50 { rates[provider.key()] = rate.into(); }
            }
            if config["tunnelSpeeds"] != rates { patch["tunnelSpeeds"] = rates; }
        }
        if let Some((id, route, kbps)) = &self.server
            && let Some(server) = servers::find(config,id)
            && servers::find(before,id) == Some(server)
            && number(&server["channelKbps"][*route]) != *kbps {
            // Derive the array from the currently locked profile. A concurrent
            // rename or removal of any other server must survive this write.
            let mut current = servers::list(config).to_vec();
            if let Some(entry) = current.iter_mut().find(|row| row["id"] == id.as_str()) {
                if !entry["channelKbps"].is_object() { entry["channelKbps"] = json!({}); }
                entry["channelKbps"][*route] = (*kbps).into();
                patch["servers"] = Value::Array(current);
            }
        }
        patch.as_object().is_some_and(|o| !o.is_empty()).then_some(patch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_successful_current_measurements_are_applied_once() {
        let baseline = json!({
            "activeServerId":"a","outputMode":"remote","routeAuto":true,
            "servers":[{"id":"a","host":"guest.invalid","channelKbps":{"direct":6000}},{"id":"b"}],
            "tunnelSpeeds":{"cloudflare":2400,"serveo":700}
        });
        let mut data = Measurements::default();
        let mut report = json!({"running":true,"results":{
            "cloudflare":{"kbps":3601},"serveo":{"error":"unavailable"},"pinggy":{"kbps":0}
        }});
        data.report(&baseline,&report);
        data.server("a",false,0);
        assert!(data.patch(&baseline,&baseline).is_none());
        report["running"] = false.into();
        data.report(&baseline,&report);
        data.server("a",true,4300);
        let mut current = baseline.clone();
        current["servers"][1]["name"] = "Recently renamed".into();
        let patch = data.patch(&baseline,&current).unwrap();
        assert_eq!(patch["tunnelSpeeds"],json!({"cloudflare":3001,"serveo":700}));
        assert_eq!(patch["servers"][0]["channelKbps"],json!({"direct":6000,"vpn":4300}));
        assert_eq!(patch["servers"][1]["name"],"Recently renamed");
        let mut saved = current.clone();
        saved["servers"] = patch["servers"].clone();
        saved["tunnelSpeeds"] = patch["tunnelSpeeds"].clone();
        assert!(same_servers(&current,&saved));
        assert!(data.patch(&baseline,&saved).is_none());
        current["servers"][0]["host"] = "another.invalid".into();
        assert!(data.patch(&baseline,&current).unwrap().get("servers").is_none());
        current["remoteBindName"] = "other card".into();
        assert!(data.patch(&baseline,&current).is_none());
        data.changed(&baseline,&saved);
        assert!(data.patch(&saved,&saved).is_none());
    }
}
