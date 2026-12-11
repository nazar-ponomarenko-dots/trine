use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::core::model_profiles::ModelClass;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreferenceMode {
    Basic,
    Stateless,
    Hybrid,
    Auto,
}

impl PreferenceMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Basic => "basic",
            Self::Stateless => "stateless",
            Self::Hybrid => "hybrid",
            Self::Auto => "auto",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "basic" | "baseline" => Some(Self::Basic),
            "stateless" => Some(Self::Stateless),
            "hybrid" => Some(Self::Hybrid),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    Safe,
    Turbo,
}

impl ApprovalMode {
    pub fn turbo(self) -> bool {
        matches!(self, Self::Turbo)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub mode: Option<PreferenceMode>,
    pub approvals: Option<ApprovalMode>,
    pub provider: Option<String>,
    pub model: Option<String>,
    /// Remembered capability class per model id (weak/medium/strong).
    pub model_classes: HashMap<String, ModelClass>,
    /// Model used by the external Oracle, independent of the main model.
    pub oracle_model: Option<String>,
}

impl Preferences {
    pub fn load(_workspace: &Path) -> Self {
        let mut prefs = Self::default();
        if let Some(global) = global_path() {
            prefs.merge_file(&global);
        }
        prefs.merge_file(&crate::core::config::data_dir().join("preferences.toml"));
        prefs
    }

    fn merge_file(&mut self, path: &Path) {
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        let Ok(next) = toml::from_str::<Self>(&text) else {
            return;
        };
        if next.mode.is_some() {
            self.mode = next.mode;
        }
        if next.approvals.is_some() {
            self.approvals = next.approvals;
        }
        if next.provider.is_some() {
            self.provider = next.provider;
        }
        if next.model.is_some() {
            self.model = next.model;
        }
        if next.oracle_model.is_some() {
            self.oracle_model = next.oracle_model;
        }
        self.model_classes.extend(next.model_classes);
    }

    pub fn save(&self, _workspace: &Path) -> Result<PathBuf, String> {
        match global_path() {
            Some(path) => Ok(write_atomic(&path, self)?),
            None => Ok(write_atomic(
                &crate::core::config::data_dir().join("preferences.toml"),
                self,
            )?),
        }
    }

    pub fn save_workspace(&self, _workspace: &Path) -> Result<PathBuf, String> {
        write_atomic(
            &crate::core::config::data_dir().join("preferences.toml"),
            self,
        )
    }

    pub fn set_mode(&mut self, mode: PreferenceMode) {
        self.mode = Some(mode);
    }

    pub fn set_turbo(&mut self, turbo: bool) {
        self.approvals = Some(if turbo {
            ApprovalMode::Turbo
        } else {
            ApprovalMode::Safe
        });
    }

    pub fn set_model(&mut self, provider: Option<&str>, model: &str) {
        self.provider = provider.map(str::to_string);
        self.model = Some(model.to_string());
    }

    pub fn model_class(&self, model: &str) -> Option<ModelClass> {
        self.model_classes.get(model).copied()
    }

    pub fn set_model_class(&mut self, model: &str, class: Option<ModelClass>) {
        match class {
            Some(class) => {
                self.model_classes.insert(model.to_string(), class);
            }
            None => {
                self.model_classes.remove(model);
            }
        }
    }

    pub fn set_oracle_model(&mut self, model: Option<&str>) {
        self.oracle_model = model.map(str::to_string);
    }

    pub fn recall(
        &self,
        provider_flag: Option<&str>,
        model_flag: Option<&str>,
        provider_exists: impl Fn(&str) -> bool,
    ) -> (Option<String>, Option<String>) {
        if model_flag.is_some() {
            return (None, None);
        }
        let saved_provider = self
            .provider
            .as_deref()
            .filter(|name| provider_exists(name));
        match (provider_flag, saved_provider, self.model.as_deref()) {
            (Some(current), Some(saved), _) if current != saved => (None, None),
            (Some(_), _, model) | (None, None, model) => (None, model.map(str::to_string)),
            (None, Some(saved), model) => (Some(saved.to_string()), model.map(str::to_string)),
        }
    }
}

fn global_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(dir).join("trine/preferences.toml"));
    }
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(|home| PathBuf::from(home).join(".config/trine/preferences.toml"))
}

fn write_atomic(path: &Path, prefs: &Preferences) -> Result<PathBuf, String> {
    let dir = path
        .parent()
        .ok_or_else(|| format!("invalid preferences path: {}", path.display()))?;
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("cannot create preferences directory: {error}"))?;
    let text = toml::to_string_pretty(prefs)
        .map_err(|error| format!("cannot serialize preferences: {error}"))?;
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, text).map_err(|error| format!("cannot save preferences: {error}"))?;
    std::fs::rename(&tmp, path).map_err(|error| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot save preferences: {error}")
    })?;
    // Preferences can carry provider details; keep the file owner-only.
    let _ = crate::core::secrets::restrict_file(path);
    Ok(path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_mode_aliases_and_safe_defaults() {
        assert_eq!(
            PreferenceMode::parse("baseline"),
            Some(PreferenceMode::Basic)
        );
        assert_eq!(
            PreferenceMode::parse("HYBRID"),
            Some(PreferenceMode::Hybrid)
        );
        assert_eq!(PreferenceMode::parse("invalid"), None);
        assert_eq!(Preferences::default().approvals, None);
    }

    #[test]
    fn model_classes_and_oracle_model_persist() {
        let mut prefs = Preferences::default();
        prefs.set_model_class("model-a", Some(ModelClass::Strong));
        prefs.set_oracle_model(Some("oracle-x"));
        let text = toml::to_string_pretty(&prefs).unwrap();
        let back: Preferences = toml::from_str(&text).unwrap();
        assert_eq!(back.model_class("model-a"), Some(ModelClass::Strong));
        assert_eq!(back.model_class("model-b"), None);
        assert_eq!(back.oracle_model.as_deref(), Some("oracle-x"));
        let mut back = back;
        back.set_model_class("model-a", None);
        assert_eq!(back.model_class("model-a"), None);
    }

    #[test]
    fn preference_round_trip() {
        let _env = crate::core::config::test_env_lock().blocking_lock();
        let dir = tempfile::tempdir().unwrap();
        unsafe {
            std::env::set_var("TRINE_DATA_DIR", dir.path());
        }
        let mut prefs = Preferences::default();
        prefs.set_mode(PreferenceMode::Hybrid);
        prefs.set_turbo(false);
        prefs.set_model(Some("ollama"), "nemotron-3.5-bolt:e4b");
        prefs.save_workspace(dir.path()).unwrap();
        let loaded: Preferences =
            toml::from_str(&std::fs::read_to_string(dir.path().join("preferences.toml")).unwrap())
                .unwrap();
        assert_eq!(loaded, prefs);
        let leftovers = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains("tmp-"))
            .count();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn later_layer_overrides_earlier_and_partial_files_merge() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("global.toml");
        std::fs::write(
            &global,
            "mode = \"basic\"\napprovals = \"safe\"\nprovider = \"ollama\"\nmodel = \"a\"\n",
        )
        .unwrap();
        let local = dir.path().join("local.toml");
        std::fs::write(&local, "mode = \"hybrid\"\n").unwrap();
        let mut prefs = Preferences::default();
        prefs.merge_file(&global);
        prefs.merge_file(&local);
        assert_eq!(prefs.mode, Some(PreferenceMode::Hybrid));
        assert_eq!(prefs.approvals, Some(ApprovalMode::Safe));
        assert_eq!(prefs.provider.as_deref(), Some("ollama"));
        assert_eq!(prefs.model.as_deref(), Some("a"));
    }

    #[test]
    fn recall_respects_explicit_flags_and_missing_providers() {
        let mut prefs = Preferences::default();
        prefs.set_model(Some("ollama"), "nemotron-3.5-bolt:e4b");
        let exists = |name: &str| name == "ollama";
        assert_eq!(
            prefs.recall(None, None, exists),
            (
                Some("ollama".to_string()),
                Some("nemotron-3.5-bolt:e4b".to_string())
            )
        );
        assert_eq!(
            prefs.recall(None, Some("gpt-4o-mini"), exists),
            (None, None)
        );
        assert_eq!(
            prefs.recall(Some("ollama"), None, exists),
            (None, Some("nemotron-3.5-bolt:e4b".to_string()))
        );
        assert_eq!(prefs.recall(Some("openai"), None, exists), (None, None));
        assert_eq!(
            prefs.recall(None, None, |_| false),
            (None, Some("nemotron-3.5-bolt:e4b".to_string()))
        );
    }

    #[test]
    fn invalid_preference_values_are_ignored() {
        let parsed: Preferences =
            toml::from_str("mode = \"unknown\"\napprovals = \"unsafe\"").unwrap_or_default();
        assert_eq!(parsed, Preferences::default());
    }
}
