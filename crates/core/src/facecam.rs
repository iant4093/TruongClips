//! Camera consent stays local to this machine. Only device identifiers from the
//! video input list are usable. A saved layer never contains a user-supplied path.
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraDevice {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FacecamConfig {
    pub device: Option<CameraDevice>,
    pub replay: bool,
    pub recording: bool,
}

impl FacecamConfig {
    pub fn valid(&self) -> bool {
        match &self.device {
            None => !self.replay && !self.recording,
            Some(d) => {
                let printable = |s: &str| {
                    !s.trim().is_empty() && s.len() <= 1024 && !s.chars().any(char::is_control)
                };
                printable(&d.id) && printable(&d.name) && !d.id.contains(':')
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CameraState {
    #[default]
    Off,
    Starting,
    Stopping,
    Live,
    Unavailable,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FacecamStatus {
    pub state: CameraState,
    pub replay: bool,
    pub recording: bool,
    pub message: Option<String>,
    /// This recording already has a closed camera track. Replay can still
    /// reconnect independently without appending unrelated camera frames.
    #[serde(default)]
    pub recording_ended: bool,
    /// Active spool payload. A recording can keep more than the replay limit.
    #[serde(default)]
    pub spool_bytes: u64,
    /// Recent source delivery, before the 30 fps output filter.
    #[serde(default)]
    pub input_fps: Option<u32>,
}

/// Normalized to remaining travel in the final cropped frame. For example,
/// x=1 keeps the camera flush right as the picture or camera size changes.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FacecamEdit {
    pub visible: bool,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub mirror: bool,
    pub sync_ms: i32,
}

impl Default for FacecamEdit {
    fn default() -> Self {
        Self {
            visible: true,
            x: 0.97,
            y: 0.96,
            width: 0.24,
            mirror: false,
            sync_ms: 0,
        }
    }
}

pub const CAMERA_FOLDER: &str = ".truongclips-facecam";

/// Stored with the existing per-capture metadata, including pending index
/// retries. The sidecar travels with the game folder when a drive is relinked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FacecamTrack {
    pub id: Uuid,
    pub offset_ms: i64,
    pub duration_ms: i64,
    pub bytes: u64,
}

impl FacecamTrack {
    pub fn from_health(raw: &str) -> Option<Self> {
        #[derive(Deserialize)]
        struct Health {
            facecam: Option<FacecamTrack>,
        }
        serde_json::from_str::<Health>(raw)
            .ok()?
            .facecam
            .filter(|track| track.duration_ms > 0 && track.bytes > 0)
    }

    pub fn path(&self, gameplay: &Path) -> Option<PathBuf> {
        Some(
            gameplay
                .parent()?
                .join(CAMERA_FOLDER)
                .join(format!("{}.mp4", self.id)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AppConfig;

    #[test]
    fn consent_cannot_be_imported_or_inferred_from_a_device() {
        let mut config = AppConfig::default();
        let old = serde_json::to_value(&config).unwrap();
        let mut old = old.as_object().unwrap().clone();
        old.remove("facecam");
        let upgrade: AppConfig = serde_json::from_value(serde_json::Value::Object(old)).unwrap();
        assert_eq!(upgrade.facecam, FacecamConfig::default());
        config.facecam.replay = true;
        assert!(config.validate().is_err());
        config.facecam.device = Some(CameraDevice {
            id: "my-device".into(),
            name: "Desk camera".into(),
        });
        assert!(config.validate().is_ok());
        assert!(!config.export_portable_json().unwrap().contains("my-device"));
        assert_eq!(
            AppConfig::import_portable_json(&serde_json::to_string(&config).unwrap())
                .unwrap()
                .facecam,
            FacecamConfig::default()
        );
        config.facecam.device.as_mut().unwrap().id = "cam:audio=Mic".into();
        assert!(config.validate().is_err());
    }

    #[test]
    fn only_opaque_companion_ids_can_be_resolved() {
        assert!(FacecamTrack::from_health(
            r#"{"facecam":{"id":"../other","bytes":1,"duration_ms":4,"offset_ms":0}}"#
        )
        .is_none());
        let track = FacecamTrack {
            id: Uuid::new_v4(),
            offset_ms: 345,
            duration_ms: 1200,
            bytes: 4567,
        };
        let raw = serde_json::json!({"facecam":track,"dropped_frames":0}).to_string();
        let t = FacecamTrack::from_health(&raw).unwrap();
        assert_eq!(
            t.path(Path::new("game/clip.mp4")).unwrap(),
            Path::new("game")
                .join(CAMERA_FOLDER)
                .join(format!("{}.mp4", track.id))
        );
    }
}
