//! What a receiver says about itself.

use super::control::{Control, decode};
use anyhow::{Context, Result};
use plist::{Dictionary, Value};

/// Feature bits, by their index in the advertised set.
mod feature {
    pub const SCREEN: u64 = 7;
    pub const DEFAULT_1080P: u64 = 28;
    pub const HEVC: u64 = 42;
    pub const STREAM_CONNECTIONS: u64 = 59;
    pub const MEDIA: u64 = 38;
    pub const LEGACY_PAIRING: u64 = 27;
    pub const THIRD_PARTY: [u64; 2] = [26, 51];
    pub const MODERN_PAIRING: [u64; 4] = [38, 43, 46, 48];
}

const PASSWORD_REQUIRED: u64 = 1 << 7;
const FORMAT_ALAC: u64 = 0x4_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

impl Size {
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    pub fn fits(self, limit: Size) -> bool {
        self.width <= limit.width && self.height <= limit.height
    }
}

impl std::fmt::Display for Size {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

impl std::str::FromStr for Size {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let parse = |part: &str| part.parse::<u32>().ok().filter(|n| (320..=7680).contains(n) && n % 2 == 0);
        text.split_once('x')
            .and_then(|(w, h)| Some(Size::new(parse(w)?, parse(h)?)))
            .ok_or_else(|| format!("{text:?} is not a resolution such as 1920x1080"))
    }
}

impl serde::Serialize for Size {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> serde::Deserialize<'de> for Size {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Info {
    pub name: String,
    pub device_id: String,
    pub features: u64,
    status: u64,
    display: Option<Size>,
    maximum: Option<Size>,
    screen_audio: Option<u64>,
}

pub fn integer(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Integer(n) => n.as_unsigned().or_else(|| n.as_signed().map(|n| n as u64)),
        Value::Real(n) if *n >= 0.0 => Some(*n as u64),
        _ => None,
    }
}

impl Info {
    pub fn fetch(control: &mut Control) -> Result<Self> {
        let body = control.request("GET", "/info", &[], "", &[])?;
        let info = decode(&body).context("decode the receiver's description")?;
        Ok(Self::parse(&info))
    }

    pub fn parse(info: &Dictionary) -> Self {
        let text = |key: &str| info.get(key).and_then(Value::as_string).unwrap_or_default().to_owned();
        let display = info.get("displays").and_then(Value::as_array).and_then(|all| all.first()?.as_dictionary());
        let size = |width: &str, height: &str| {
            let (w, h) = (integer(display?.get(width))?, integer(display?.get(height))?);
            (w > 0 && h > 0).then(|| Size::new(w as u32, h as u32))
        };
        Self {
            name: text("name"),
            device_id: text("deviceID"),
            features: integer(info.get("features")).unwrap_or_default(),
            status: integer(info.get("statusFlags")).unwrap_or_default(),
            display: size("widthPixels", "heightPixels").or_else(|| size("width", "height")),
            maximum: size("widthPixelsMax", "heightPixelsMax"),
            screen_audio: info
                .get("supportedFormats")
                .and_then(Value::as_dictionary)
                .and_then(|formats| integer(formats.get("screenStream"))),
        }
    }

    fn has(&self, bit: u64) -> bool {
        self.features & 1 << bit != 0
    }

    fn any(&self, bits: &[u64]) -> bool {
        bits.iter().any(|bit| self.has(*bit))
    }

    pub fn shows_screens(&self) -> bool {
        self.has(feature::SCREEN)
    }

    pub fn needs_password(&self) -> bool {
        self.status & PASSWORD_REQUIRED != 0
    }

    /// Whether streams are protected by keys from pairing rather than FairPlay.
    pub fn modern_pairing(&self) -> bool {
        self.any(&feature::MODERN_PAIRING)
    }

    /// Whether to try the original pairing type before the screen-capture one.
    pub fn prefers_original_pairing(&self) -> bool {
        !self.modern_pairing() || self.any(&feature::THIRD_PARTY)
    }

    /// Whether pair-verify may ask for keys of a paired device.
    pub fn paired_device_keys(&self) -> bool {
        self.modern_pairing() || !self.has(feature::LEGACY_PAIRING)
    }

    pub fn hevc(&self) -> bool {
        self.has(feature::HEVC)
    }

    pub fn stream_connections(&self) -> bool {
        self.has(feature::STREAM_CONNECTIONS)
    }

    /// Whether sound that goes with a screen may be in a format this program can
    /// send. Some receivers only take AAC-ELD there.
    pub fn alac(&self) -> bool {
        self.screen_audio.is_none_or(|formats| formats == 0 || formats & FORMAT_ALAC != 0)
    }

    /// Whether the receiver can be a loudspeaker without showing anything.
    pub fn plays_sound(&self) -> bool {
        self.has(feature::MEDIA)
    }

    /// The largest picture the receiver takes in the given codec.
    pub fn canvas(&self, hevc: bool) -> Size {
        let nominal = self.display.unwrap_or(if self.has(feature::DEFAULT_1080P) {
            Size::new(1920, 1080)
        } else {
            Size::new(1280, 720)
        });
        let maximum = self.maximum.unwrap_or(nominal);
        let largest = Size::new(nominal.width.max(maximum.width), nominal.height.max(maximum.height));
        let limit = if hevc { Size::new(3840, 2160) } else { Size::new(1920, 1080) };
        if largest.fits(limit) { largest } else { limit }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(features: u64) -> Info {
        Info { features, ..Info::default() }
    }

    #[test]
    fn third_party_tv_uses_original_pairing_with_modern_keys() {
        // Feature set of a VIDAA television.
        let tv = info(255525703439583952);
        assert!(tv.shows_screens() && tv.modern_pairing() && tv.prefers_original_pairing());
        assert!(tv.paired_device_keys() && tv.hevc() && !tv.stream_connections());
    }

    #[test]
    fn apple_receiver_uses_screen_capture_pairing() {
        let tv = info(0x3c177fde4a7fdfd5);
        assert!(tv.modern_pairing() && !tv.prefers_original_pairing() && tv.stream_connections());
    }

    #[test]
    fn canvas_follows_codec_and_maximum() {
        let mut tv = info(1 << feature::HEVC);
        tv.display = Some(Size::new(1920, 1080));
        tv.maximum = Some(Size::new(3840, 2160));
        assert_eq!(tv.canvas(true), Size::new(3840, 2160));
        assert_eq!(tv.canvas(false), Size::new(1920, 1080));
        tv.maximum = None;
        assert_eq!(tv.canvas(true), Size::new(1920, 1080));
    }

    #[test]
    fn sizes_are_validated() {
        assert_eq!("3840x2160".parse(), Ok(Size::new(3840, 2160)));
        for bad in ["", "1920", "1921x1080", "0x0", "99999x2"] {
            assert!(bad.parse::<Size>().is_err(), "{bad}");
        }
    }
}
