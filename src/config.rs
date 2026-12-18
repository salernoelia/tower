use crate::contact_sheet::SheetOptions;
use crate::exporter::ExportOptions;
use crate::ops::RenameSpec;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AppTheme {
    #[default]
    #[serde(alias = "Auto")]
    System,
    #[serde(alias = "Modern")]
    Dark,
    #[serde(alias = "Classic")]
    Light,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ViewMode {
    #[default]
    Grid,
    Film,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub theme: AppTheme,
    #[serde(default)]
    pub calculate_hashes: bool,
    #[serde(default)]
    pub last_folder: Option<PathBuf>,
    #[serde(default)]
    pub recent_folders: Vec<PathBuf>,
    #[serde(default = "default_tile")]
    pub tile_size: f32,
    #[serde(default)]
    pub view: ViewMode,
    #[serde(default = "default_true")]
    pub show_names: bool,
    /// Face crops above the filmstrip image.
    #[serde(default)]
    pub show_faces: bool,
    #[serde(default)]
    pub rename: RenameSpec,
    #[serde(default)]
    pub export: ExportOptions,
    #[serde(default)]
    pub sheet: SheetOptions,
}

fn default_true() -> bool {
    true
}

fn default_tile() -> f32 {
    200.0
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            theme: AppTheme::System,
            calculate_hashes: false,
            last_folder: None,
            recent_folders: Vec::new(),
            tile_size: default_tile(),
            view: ViewMode::Grid,
            show_names: true,
            show_faces: false,
            rename: RenameSpec::default(),
            export: ExportOptions::default(),
            sheet: SheetOptions::default(),
        }
    }
}

impl AppConfig {
    pub fn config_file_path() -> PathBuf {
        config_dir().join("config.json")
    }

    pub fn load() -> Self {
        fs::read_to_string(Self::config_file_path())
            .ok()
            .and_then(|c| serde_json::from_str::<Self>(&c).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        let path = Self::config_file_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        fs::write(&path, json).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn push_recent(&mut self, dir: PathBuf) {
        self.recent_folders.retain(|d| d != &dir);
        self.recent_folders.insert(0, dir.clone());
        self.recent_folders.truncate(8);
        self.last_folder = Some(dir);
    }
}

pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("TOWER_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(roaming) = dirs::data_dir() {
            return roaming.join("tower");
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(home) = dirs::home_dir() {
            return home.join("Library/Application Support/tower");
        }
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        if let Some(data) = dirs::data_dir() {
            return data.join("tower");
        }
    }

    PathBuf::from(".tower")
}
