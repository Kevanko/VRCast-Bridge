//! Pairing uses expiring six-digit codes or the user's optional PIN.
//! A presented device token is never put into a status or event snapshot.
use std::collections::VecDeque;
use std::net::IpAddr;
use std::time::{Duration, Instant};

use anyhow::{Result, bail, ensure};
use axum::http::StatusCode;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::RngCore;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use super::{Phone, string};

const LIFE: Duration = Duration::from_secs(600);
const WINDOW: Duration = Duration::from_secs(300);
const MAX_CLIENTS: usize = 20;

#[derive(Default)]
pub(super) struct Pairing {
    current: Option<(String, Instant)>,
    failures: VecDeque<(Option<IpAddr>, Instant)>,
}

impl Pairing {
    fn rotate(&mut self) {
        loop {
            let code = format!("{:06}", rand::random_range(0..1_000_000u32));
            if self.current.as_ref().is_none_or(|(last, _)| *last != code) {
                self.current = Some((code, Instant::now()));
                return;
            }
        }
    }

    fn code(&mut self) -> &str {
        if self.current.as_ref().is_none_or(|(_, at)| at.elapsed() >= LIFE) { self.rotate(); }
        &self.current.as_ref().expect("issued a pairing code").0
    }

    fn limited(&mut self, peer: IpAddr) -> bool {
        self.failures.retain(|(_, at)| at.elapsed() < WINDOW);
        self.failures.len() >= 15 || self.failures.iter().filter(|(ip, _)| *ip == Some(peer)).count() >= 5
    }

    fn accepted(&mut self, peer: IpAddr) {
        // A successful pairing clears that peer's consecutive failures.
        // Keep the five-minute global counter independent, just like 0.62.
        for (ip, _) in &mut self.failures {
            if *ip == Some(peer) { *ip = None; }
        }
    }
}

pub(super) fn records(config: &Value) -> &[Value] {
    config["pairedPhones"].as_array().map(Vec::as_slice).unwrap_or_default()
}

pub(super) fn fixed_pin(config: &Value) -> Option<&str> {
    config["accessPin"].as_str().filter(|s| (4..=8).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_digit()))
}

fn clean_name(value: &Value) -> String {
    let name: String = string(value).chars().filter(|c| !c.is_control()).collect();
    name.trim().chars().take(40).collect()
}

fn digest(secret: &str) -> String {
    format!("{:x}", Sha256::digest(secret.as_bytes()))
}

fn equal(stored: &str, hash: &str) -> bool {
    bool::from(stored.as_bytes().ct_eq(hash.as_bytes()))
}

/// Pass only a token hash and opaque device ID to long-lived SSE or media
/// streams. Re-evaluate the record on every new event and after revocation.
#[derive(Clone)]
pub(super) struct Device {
    pub id: String,
    hash: String,
    generation: u64,
}

impl Device {
    fn matches(&self, item: &Value) -> bool {
        item["id"] == self.id && equal(string(&item["hash"]), &self.hash)
    }
}

impl Phone {
    pub(super) fn authenticate(&self, secret: &str) -> Option<Device> {
        if secret.is_empty() || secret.len() > 256 || !secret.is_ascii() { return None; }
        let hash = digest(secret);
        self.0.library.with_config(|config| {
            if config["lanAccess"] != true { return None; }
            let item = records(config).iter().find(|item| equal(string(&item["hash"]), &hash))?;
            Some(Device { id: string(&item["id"]).to_owned(), hash,
                generation: self.0.generation.load(std::sync::atomic::Ordering::Acquire) })
        })
    }

    pub(super) fn valid(&self, device: &Device) -> bool {
        self.0.generation.load(std::sync::atomic::Ordering::Acquire) == device.generation &&
        self.0.library.with_config(|config| config["lanAccess"] == true
            && records(config).iter().any(|item| device.matches(item)))
    }

    async fn save(&self, clients: Vec<Value>) -> Result<()> {
        self.0.library.configure(json!({"pairedPhones":clients})).await?;
        let _ = self.0.changed.send(());
        Ok(())
    }

    pub(super) async fn pair(&self, ip: IpAddr, body: &Value) -> Result<Value, (StatusCode, &'static str)> {
        let mut pairing = self.0.pairing.lock().await;
        if pairing.limited(ip) {
            return Err((StatusCode::TOO_MANY_REQUESTS, "Слишком много попыток. Подождите пять минут."));
        }
        let raw = match &body["code"] {
            Value::String(code) => code.clone(),
            Value::Number(code) => code.to_string(),
            _ => String::new(),
        };
        let code: String = raw.chars().filter(char::is_ascii_digit).take(9).collect();
        let given = digest(&code);
        let one_use = equal(&given, &digest(pairing.code()));
        let (enabled, has_pin, stable) = self.0.library.with_config(|config| {
            let pin = fixed_pin(config);
            (config["lanAccess"] == true, pin.is_some(), pin.is_some_and(|s| equal(&given, &digest(s))))
        });
        if !enabled { return Err((StatusCode::FORBIDDEN, "Пульт выключен.")); }
        if !one_use && !stable {
            pairing.failures.push_back((Some(ip), Instant::now()));
            return Err((StatusCode::FORBIDDEN, if has_pin { "Неверный PIN." }
                else { "Неверный код. Он показан в настройках программы на ПК." }));
        }
        let mut secret = [0u8; 24];
        rand::rng().fill_bytes(&mut secret);
        let token = URL_SAFE_NO_PAD.encode(secret);
        let name = clean_name(&body["name"]);
        let kind = match string(&body["kind"]) { "pc" => "pc", "web" => "web", _ => "phone" };
        let device = json!({
            "id": &Uuid::new_v4().simple().to_string()[..8],
            "name": if name.is_empty() { "Устройство" } else { &name },
            "kind":kind, "hash":digest(&token), "at":chrono::Utc::now().to_rfc3339(),
        });
        let mut paired = self.0.library.with_config(|cfg| records(cfg).iter().take(MAX_CLIENTS - 1).cloned().collect::<Vec<_>>());
        paired.insert(0, device);
        // Establish a stable PC identity on successful pairing, never on a
        // read-only discovery request. Preserve pre-existing 0.62.x IDs.
        let mut patch = json!({"pairedPhones":paired});
        if self.0.library.with_config(|cfg| string(&cfg["deviceId"]).is_empty()) {
            patch["deviceId"] = self.0.device_id.clone().into();
        }
        self.0.library.configure(patch).await.map_err(|_|
            (StatusCode::INTERNAL_SERVER_ERROR,"Не удалось сохранить привязку."))?;
        let _ = self.0.changed.send(());
        pairing.rotate();
        pairing.accepted(ip);
        Ok(json!({"token":token}))
    }

    pub(super) async fn forget(&self, device: &Device) -> Result<()> {
        let _exclusive = self.0.pairing.lock().await;
        ensure!(self.valid(device), "Устройство не привязано.");
        let others = self.0.library.with_config(|config| records(config).iter()
            .filter(|item| !device.matches(item)).cloned().collect());
        self.save(others).await
    }

    /// The native controller is the only caller of these routes. The phone
    /// router does not call this method, even on loopback.
    pub async fn request(&self, method: &str, path: &str, body: Value) -> Result<Value> {
        if (method, path) == ("GET", "/api/lan-info") { return Ok(self.lan_info(true, None).await); }
        let mut pairing = self.0.pairing.lock().await;
        let mut items = self.0.library.with_config(|cfg| records(cfg).to_vec());
        match (method, path) {
            ("GET", "/api/pair/pin") => {}
            ("POST", "/api/pair/pin/rotate") => pairing.rotate(),
            ("POST", "/api/pair/clear") => {
                self.save(Vec::new()).await?;
                items.clear();
                pairing.rotate();
            }
            ("POST", "/api/pair/remove") => {
                let id = string(&body["id"]);
                ensure!(!id.is_empty(), "Укажите устройство.");
                items.retain(|item| item["id"] != id);
                let remaining = items.len();
                self.save(items).await?;
                return Ok(json!({"phones":remaining}));
            }
            ("POST", "/api/pair/rename") => {
                let name = clean_name(&body["name"]);
                ensure!(!name.is_empty(), "Имя не может быть пустым.");
                let Some(item) = items.iter_mut().find(|p| p["id"] == body["id"]) else {
                    bail!("Устройство не найдено.");
                };
                item["name"] = name.into();
                let remaining = items.len();
                self.save(items).await?;
                return Ok(json!({"phones":remaining}));
            }
            _ => bail!("Неизвестная команда пульта."),
        }
        Ok(json!({"pin":pairing.code(),"phones":items.len()}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn one_time_codes_expire_and_attempt_limits_are_per_peer_and_global() {
        let mut state = Pairing::default();
        let original = state.code().to_owned();
        assert_eq!(original.len(), 6);
        state.current.as_mut().unwrap().1 = Instant::now() - LIFE;
        assert_ne!(state.code(), original);
        let peer = IpAddr::V4(Ipv4Addr::LOCALHOST);
        for _ in 0..5 { state.failures.push_back((Some(peer), Instant::now())); }
        assert!(state.limited(peer));
        state.accepted(peer);
        assert!(!state.limited(peer));
        for n in 2..12 { state.failures.push_back((Some(IpAddr::from([192,168,0,n])), Instant::now())); }
        assert!(state.limited(IpAddr::from([10,0,0,1])));
        for (_, at) in &mut state.failures { *at = Instant::now() - WINDOW; }
        assert!(!state.limited(peer));
        assert!(state.failures.is_empty());
    }
}
