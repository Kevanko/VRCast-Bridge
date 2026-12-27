//! Session settings shared by media, screen, pause and standby producers.

use serde_json::{Value, json};

pub(super) fn number(value: &Value, fallback: f64) -> f64 {
    value.as_f64()
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
        .filter(|v| v.is_finite())
        .unwrap_or(fallback)
}

pub(super) fn speed(settings: &Value) -> f64 {
    number(&settings["playbackSpeed"], 1.0).clamp(0.5, 2.0)
}

pub(super) fn level(settings: &Value) -> f64 {
    number(&settings["mediaVolume"], 1.0).clamp(0.0, 4.0)
}

pub(super) fn gpu_allowed(settings: &Value) -> bool {
    settings["encoderMode"] != "cpu" && std::env::var("VRCAST_NO_GPU").as_deref() != Ok("1")
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(super) enum Encoder {
    Nvenc,
    Amf { idr: bool },
    Qsv,
    #[default]
    Cpu,
}

impl Encoder {
    pub fn codec(self) -> &'static str {
        match self {
            Self::Nvenc => "h264_nvenc",
            Self::Amf { .. } => "h264_amf",
            Self::Qsv => "h264_qsv",
            Self::Cpu => "libx264",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Nvenc => "Видеокарта NVIDIA",
            Self::Amf { .. } => "Видеокарта AMD",
            Self::Qsv => "Видеокарта Intel",
            Self::Cpu => "Процессор",
        }
    }
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Limits {
    pub light: bool,
    pub max_fps: Option<u32>,
    pub max_height: Option<u32>,
    pub uplink: Option<u32>,
}

impl Limits {
    /// Temporary degradation must never be persisted to the user's settings.
    pub fn reduce(&mut self, current: Profile) -> bool {
        if current.encoder == Encoder::Cpu && !self.light {
            self.light = true;
        } else if current.fps > 30 {
            self.max_fps = Some(30);
        } else if current.height > 720 {
            self.max_height = Some(720);
        } else if current.height > 480 {
            self.max_height = Some(480);
        } else {
            return false;
        }
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Profile {
    pub fps: u32,
    pub height: u32,
    pub bitrate: u32,
    pub encoder: Encoder,
    pub remote: bool,
    pub light: bool,
}

impl Profile {
    /// Only NVENC uses different local and remote rate control. Replacing
    /// an identical encoder for a routing-only edit needlessly resets the
    /// input, audio capture and monitor even when the stream shape is stable.
    pub fn same_encoding(self, other:Self) -> bool {
        let remote=if self.encoder==Encoder::Nvenc {self.remote} else {other.remote};
        Self {remote,..self}==other
    }

    pub fn from_settings(settings: &Value, detected: Encoder, limit: Limits) -> Self {
        let height = |name: &str| match settings[name].as_str() {
            Some("1080p") => 1080,
            Some("480p") => 480,
            _ => 720,
        };
        let fps = |name: &str| if number(&settings[name], 60.0) == 60.0 { 60 } else { 30 };
        // Changing resolution just because playback starts breaks AVPro clients
        // already watching standby. All producers share a single wire format.
        let mut h = height("quality").max(height("mediaQuality")).min(limit.max_height.unwrap_or(1080));
        let mut f = fps("fps").max(fps("mediaFps")).min(limit.max_fps.unwrap_or(60));
        let explicit = number(&settings["videoBitrate"], 0.0).round() as u32;
        let tunnel = settings["outputMode"] == "tunnel";
        let server = settings["outputMode"] == "remote";
        let tunnel_budget = number(&settings["tunnelBudgetKbps"], 0.0) as u32;
        let server_budget = number(&settings["remoteBudgetKbps"], 0.0) as u32;
        if tunnel && tunnel_budget < 4500 {
            f = 30;
            h = h.min(if (1..1500).contains(&tunnel_budget) { 480 } else { 720 });
        }
        if server && explicit == 0 && server_budget > 0 {
            if server_budget < 3600 { h = h.min(720); }
            if server_budget < 2400 { f = 30; }
            if server_budget < 1200 { h = 480; }
        }
        let mut rate = match (h, f) {
            (1080, 60) => 8000,
            (1080, _) => 5500,
            (480, 60) => 2200,
            (480, _) => 1500,
            (_, 60) => 4800,
            _ => 3200,
        };
        if explicit > 0 {
            rate = explicit;
        } else if server {
            // Until the first measurement, avoid saturating an unknown
            // uplink. A measured server budget already includes headroom.
            rate = rate.min(if server_budget > 0 { server_budget } else { 4500 });
        }
        // A saved speed estimate is not a reason to override a manual
        // target. Only real, sustained publisher backpressure can impose
        // a temporary ceiling when automatic protection is enabled.
        if server && (explicit==0 || settings["autoQuality"]!=false)
            && let Some(cap) = limit.uplink {
            rate = rate.min(cap);
        }
        if tunnel {
            rate = rate.min(if tunnel_budget == 0 { 2200 } else { tunnel_budget });
        }
        Self {
            height: h,
            fps: f,
            bitrate: rate.clamp(600, 20_000),
            encoder: if gpu_allowed(settings) { detected } else { Encoder::Cpu },
            remote: tunnel || server,
            light: limit.light,
        }
    }

    pub fn width(self) -> u32 {
        (self.height * 8 + 4) / 9 * 2
    }

    pub fn scale(self) -> String {
        let (w, h) = (self.width(), self.height);
        format!("scale={w}:{h}:force_original_aspect_ratio=decrease:force_divisible_by=2:flags=fast_bilinear,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1")
    }

    pub fn describe(self, settings: &Value) -> Value {
        json!({
            "quality": format!("{}p", self.height),
            "fps": self.fps,
            "bitrateKbps": self.bitrate,
            "encoderMode": settings["encoderMode"].as_str().unwrap_or("auto")
        })
    }

    pub fn frame_ticks(self) -> i64 {
        90_000 / i64::from(self.fps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_wire_format_across_sources_and_all_six_quality_steps() {
        for (height, fps, width, rate) in [
            (480, 30, 854, 1500), (480, 60, 854, 2200), (720, 30, 1280, 3200),
            (720, 60, 1280, 4800), (1080, 30, 1920, 5500), (1080, 60, 1920, 8000),
        ] {
            let config = json!({"quality":format!("{height}p"),"mediaQuality":"480p","fps":30,"mediaFps":fps});
            let p = Profile::from_settings(&config, Encoder::Cpu, Limits::default());
            assert_eq!((p.height, p.fps, p.width(), p.bitrate), (height, fps, width, rate));
        }
    }

    #[test]
    fn bandwidth_and_user_limits_have_separate_lifetimes() {
        let mut config = json!({"outputMode":"tunnel","quality":"1080p","videoBitrate":8000});
        let read = |s: &Value| {
            let p = Profile::from_settings(s, Encoder::Cpu, Limits::default());
            (p.height, p.fps, p.bitrate)
        };
        assert_eq!(read(&config), (720, 30, 2200));
        config["tunnelBudgetKbps"] = json!(1150);
        assert_eq!(read(&config), (480, 30, 1150));
        config["tunnelBudgetKbps"] = json!(8500);
        assert_eq!(read(&config), (1080, 60, 8000));
        config["outputMode"] = json!("remote");
        config["remoteBudgetKbps"] = json!(1000);
        assert_eq!(read(&config), (1080, 60, 8000));
        let emergency=Limits{uplink:Some(5600),..Default::default()};
        config["autoQuality"]=json!(true);
        assert_eq!(Profile::from_settings(&config,Encoder::Cpu,emergency).bitrate,5600);
        assert_eq!(config["videoBitrate"],8000);
        config["autoQuality"]=json!(false);
        assert_eq!(Profile::from_settings(&config,Encoder::Cpu,emergency).bitrate,8000);
        config["autoQuality"]=json!(true);
        config["videoBitrate"] = json!(0);
        assert_eq!(read(&config), (480, 30, 1000));
        config["remoteBudgetKbps"] = json!(0);
        assert_eq!(read(&config), (1080, 60, 4500));
        config["remoteBudgetKbps"] = json!(8500);
        assert_eq!(read(&config), (1080, 60, 8000));
        let limited = Limits { uplink:Some(2370), ..Default::default() };
        assert_eq!(Profile::from_settings(&config, Encoder::Cpu, limited).bitrate, 2370);
        config["outputMode"] = json!("local");
        let mut limits = Limits::default();
        for expected in [(1080, 60), (1080, 30), (720, 30), (480, 30)] {
            let p = Profile::from_settings(&config, Encoder::Cpu, limits);
            assert!(limits.reduce(p));
            let p = Profile::from_settings(&config, Encoder::Cpu, limits);
            assert_eq!((p.height, p.fps), expected);
        }
        assert_eq!(read(&config), (1080, 60, 8000));
    }
}
